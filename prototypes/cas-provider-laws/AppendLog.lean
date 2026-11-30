import ModelCheck

/-! # One serial append-log commit over an arbitrary previously committed prefix

`prefix` counts complete groups, not bytes. A group can contain many records.
The commit file names a length and a chain tip. A synced inode survives, and
an atomic rename before directory sync may recover either name. No storage
device is assumed to make an unsynced data write atomic.
-/
namespace AppendLog

inductive Phase where
  | idle | writing | written | dataSynced | tempWritten | tempSynced | renamed
  | dirSynced | published | acked | syncFailed | rolledBack | rollbackFailed
  | tempFailed | dirFailed
  deriving DecidableEq, Repr

/-- Single writer, from first data byte to caller acknowledgement. -/
def advance : Phase → Phase
  | .idle => .writing | .writing => .written | .written => .dataSynced
  | .dataSynced => .tempWritten | .tempWritten => .tempSynced | .tempSynced => .renamed
  | .renamed => .dirSynced | .dirSynced => .published | .published => .acked
  | p => p

inductive Fault where | fsync | rollback (succeeds : Bool) | tempSync | dirSync

/-- After either sync error the writer cannot acknowledge a new append. -/
def fail (p : Phase) : Fault → Phase
  | .fsync => if p = .written then .syncFailed else p
  | .rollback ok => if p = .syncFailed then (if ok then .rolledBack else .rollbackFailed) else p
  | .tempSync => if p = .tempWritten then .tempFailed else p
  | .dirSync => if p = .renamed then .dirFailed else p

inductive Tail where | empty | short | partialFrame | wholeFrame | invalid
  deriving DecidableEq, Repr

/-- The append log uses a 48-byte group header. -/
def headerBytes : Nat := 48

/-- Can a completion of the visible low length bytes fit the remaining body?
With one record all remaining payload belongs to it. With two or more, a later
record can take any spare payload. More headers can only reduce that space. -/
def lengthFits (body slots budget len seen : Nat) : Bool :=
  let modulus := 256 ^ (min seen 4)
  let low := len % modulus
  let least := ((body - budget) + 35) / 36
  let multi := max 2 least
  (slots ≥ 1 && body ≥ 36 && least ≤ 1 && (body - 36) % modulus == low) ||
    (slots ≥ multi && 36 * multi + low ≤ body)

/-- The length check admits exactly the layouts that can fit some positive
number of remaining record headers and the available payload budget. -/
theorem lengthFits_iff (body slots budget len seen : Nat) :
    lengthFits body slots budget len seen = true ↔ ∃ count, 1 ≤ count ∧ count ≤ slots ∧
      36 * count ≤ body ∧ body - 36 * count ≤ budget ∧
      (if count = 1 then (body - 36) % (256 ^ min seen 4) = len % (256 ^ min seen 4)
       else len % (256 ^ min seen 4) ≤ body - 36 * count) := by
  simp only [lengthFits, Bool.or_eq_true, Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq]
  constructor
  · intro h
    rcases h with h | h
    · exact ⟨1, by simp; omega⟩
    · refine ⟨max 2 ((body - budget + 35) / 36), ?_⟩
      split <;> omega
  · rintro ⟨count, h⟩
    split at h <;> omega

/-- Record length on disk and observations of digest comparisons. The hash
itself is abstract. For empty payloads its known bytes can be compared early. -/
structure Record where
  len : Nat
  fresh : Bool := true
  hashMatches : Bool := true
  badEmptyDigestByte : Option Nat := none

def matchesThrough (badByte : Option Nat) (present : Nat) : Bool :=
  badByte.all (· ≥ present)

/-- Inspect records in order. `available` counts only bytes actually on disk.
Unwritten length bytes and unfinished nonempty payloads are unknown. -/
def recordsOK (body slots budget available : Nat) : List Record → Bool
  | [] => body == 0 || (available == 0 && lengthFits body slots budget 0 0)
  | r :: rs =>
    lengthFits body slots budget r.len available &&
    (available < 4 || r.len != 0 || matchesThrough r.badEmptyDigestByte (min 32 (available - 4))) &&
    (available < 36 || r.fresh) &&
    (available < 36 + r.len || (r.hashMatches &&
      recordsOK (body - (36 + r.len)) (slots - 1) (budget - r.len) (available - (36 + r.len)) rs))

/-- A complete header selects one aligned frame. Compare all checks whose
bytes are present, even when the end of that frame is past EOF. -/
def classify (bytes : Nat) (validatedSize : Option Nat) (prefixOK : Bool) : Tail :=
  if bytes = 0 then .empty else if bytes < headerBytes then .short else
    match validatedSize with
    | none => .invalid
    | some size => if !prefixOK || size < bytes then .invalid else
        if bytes < size then .partialFrame else .wholeFrame

/-- Durable frame count selected by the recovered commit filename. -/
def boundary (n : Nat) (newName : Bool) : Phase → Nat
  | .renamed | .dirFailed => if newName then n+1 else n
  | .dirSynced | .published | .acked => n+1
  | _ => n

/-- Disk image after a crash. `unsynced` ranges over prefix writes of the
single append, including no bytes and the whole frame. -/
def crash (n : Nat) (p : Phase) (newName : Bool) (unsynced : Tail) : Nat × Tail :=
  let endPos := boundary n newName p
  (endPos, if endPos = n+1 then .empty else match p with
    | .idle => .empty
    | .writing | .written | .syncFailed | .rolledBack | .rollbackFailed => unsynced
    | _ => .wholeFrame)

inductive Recovery where | reject | openAt (groups : Nat) (truncate : Bool)
  deriving DecidableEq, Repr

/-- Validate the named prefix first. Only an admissible single suffix beyond
it may be trimmed. A whole *uncommitted* frame is an incomplete transaction. -/
def recover (validPrefix : Bool) (image : Nat × Tail) : Recovery :=
  if !validPrefix then .reject else match image.2 with
    | .invalid => .reject | .empty => .openAt image.1 false
    | .short | .wholeFrame | .partialFrame => .openAt image.1 true

/-- Nonempty sub-header fragments are trimmed regardless of their contents. -/
theorem short_trim (n bytes : Nat) (nonempty : bytes ≠ 0) (short : bytes < headerBytes)
    (size : Option Nat) (validFrame : Bool) :
    recover true (n, classify bytes size validFrame) = .openAt n true := by
  simp [recover, classify, nonempty, short]

/-- A complete but invalid header cannot be silently truncated. -/
theorem invalid_header_refused (n bytes : Nat) (full : headerBytes ≤ bytes) (ok : Bool) :
    recover true (n, classify bytes none ok) = .reject := by
  have nonempty : bytes ≠ 0 := by unfold headerBytes at full; omega
  simp [recover, classify, nonempty, Nat.not_lt.mpr full]

/-- A failed available check refuses open at *any* cut after the header. -/
theorem invalid_frame_refused (n bytes size : Nat) (full : headerBytes ≤ bytes)
    : recover true (n, classify bytes (some size) false) = .reject := by
  have nonempty : bytes ≠ 0 := by unfold headerBytes at full; omega
  simp [recover, classify, nonempty, Nat.not_lt.mpr full]

/-- A later valid record cannot hide an impossible length or a bad complete payload. -/
theorem bad_record_refused (body slots budget avail : Nat) (r : Record) (rest : List Record)
    (bad : lengthFits body slots budget r.len avail = false ∨
      (36 + r.len ≤ avail ∧ r.hashMatches = false)) :
    recordsOK body slots budget avail (r :: rest) = false := by
  rcases bad with h | ⟨h, m⟩ <;> simp [recordsOK, *, Nat.not_lt.mpr] <;> omega

theorem beyond_one_frame_refused (n bytes size : Nat) (full : headerBytes ≤ bytes)
    (extra : size < bytes) : recover true (n, classify bytes (some size) true) = .reject := by
  have nonempty : bytes ≠ 0 := by unfold headerBytes at full; omega
  simp [recover, classify, nonempty, Nat.not_lt.mpr full, extra]

/-- A successful rebuild always ends at exactly the validated boundary. -/
theorem recovered_boundary (v : Bool) (n k : Nat) (t : Tail) (trim : Bool)
    (h : recover v (n,t) = .openAt k trim) : v = true ∧ k = n ∧
      (trim = true → t = .short ∨ t = .partialFrame ∨ t = .wholeFrame) := by
  cases v <;> cases t <;> simp_all [recover]

/-- No crash choice moves the boundary behind prior acknowledgements. -/
theorem prefix_survives (n : Nat) (p : Phase) (name : Bool) (t : Tail) :
    n ≤ (crash n p name t).1 := by cases p <;> cases name <;> simp [crash, boundary]

theorem ack_survives (n : Nat) (name : Bool) (t : Tail) :
    recover true (crash n .acked name t) = .openAt (n+1) false := by simp [crash, boundary, recover]

/-- Even during a *later* append, any prefix-write crash over an intact log
successfully reopens with all old acknowledged groups. Invalid images instead
take the explicit refusal path in `recover`. -/
theorem reopen_preserves_acks (n : Nat) (p : Phase) (name : Bool) (t : Tail) (ok : t ≠ .invalid) :
    ∃ k b, recover true (crash n p name t) = .openAt k b ∧ n ≤ k := by
  cases p <;> cases name <;> cases t <;> simp_all [crash, boundary, recover]

/-- After failed data sync even a failed truncate and a fully written tail
cannot expose the new group. Malformed data can instead refuse open. -/
theorem failed_sync_invisible (n : Nat) (name rollback : Bool) (t : Tail) (k : Nat) (b : Bool)
    (h : recover true (crash n (fail (fail .written .fsync) (.rollback rollback)) name t) =
      .openAt k b) : k = n := by
  cases rollback <;> cases t <;> simp_all [recover, crash, boundary, fail]

/-- Live readers get the old index until the entire new group is installed. -/
def readGroup {α : Type} (p : Phase) (records : List α) : List α :=
  match p with | .published | .acked => records | _ => []

theorem atomic_read {α : Type} (p : Phase) (records : List α) :
    readGroup p records = [] ∨ readGroup p records = records := by cases p <;> simp [readGroup]

/-- Both crash resolutions of the failed parent sync, with valid data. -/
theorem dir_failure (n : Nat) :
    recover true (crash n (fail .renamed .dirSync) false .empty) = .openAt n true ∧
    recover true (crash n (fail .renamed .dirSync) true .empty) = .openAt (n+1) false := by
  simp [recover, crash, boundary, fail]

/-- Two malformed frames: an impossible length and a complete bad record with no footer. -/
example : recordsOK 68 128 (2^22) 36 [{len := 0xffffffff}] = false ∧
    recordsOK 68 128 (2^22) 68 [{len := 32, hashMatches := false}] = false := by decide

/-- The fixtures have one 32-byte record, an empty record, or two records
(8192 and 4 bytes). Cuts and mutations are applied to the writer's actual bytes in Rust. -/
def fixtureTail (layout : String) (bytes : Nat) (damage : String) : Tail :=
  let lengths := if layout = "multi" then [8192, 4] else if layout = "empty" then [0] else [32]
  let body := lengths.sum + 36 * lengths.length
  let size := ((48 + body + 32 + 4095) / 4096) * 4096
  let records := lengths.zipIdx.map fun (len, i) => ({
    len := if i = 0 && damage = "length" then 0xffffffff else
      if i = 0 && damage = "remainder" then 31 else len
    fresh := !(i = 0 && damage = "duplicate")
    hashMatches := !(i = 0 && damage = "payload" || i = 1 && damage = "secondPayload" ||
      damage = "emptyDigest" || damage = "duplicate")
    badEmptyDigestByte := if damage = "emptyDigest" then some 0 else none } : Record)
  let ok := recordsOK body 128 (2^22) (min body (bytes - 48)) records &&
    matchesThrough (if damage = "padding" then some 0 else none) (bytes - (48 + body)) &&
    matchesThrough (if damage = "footer" then some 0 else none) (bytes - (size - 32))
  classify bytes (if damage = "header" || damage = "magic" || damage = "chain" then none else some size) ok

open ModelCheck in
/-- Each expected open, trim or refusal comes from the same recovery function. -/
def document (_ : Nat) : Json := Id.run do
  let cases : List (String × Nat × String) :=
   ([0, 1, 47, 48, 4096, 12256, 12287, 12288].map fun n => ("multi", n, "")) ++
   [("multi", 16, "header"), ("multi", 47, "magic"), ("multi", 48, "magic"),
    ("multi", 48, "header"), ("multi", 48, "chain"), ("multi", 12288, "payload"),
    ("multi", 8316, "payload"), ("multi", 8316, "secondPayload"),
    ("single", 84, ""), ("single", 84, "length"), ("single", 49, "length"),
    ("single", 49, "remainder"), ("single", 115, "payload"), ("single", 116, "payload"),
    ("single", 83, "duplicate"), ("single", 84, "duplicate"),
    ("empty", 52, "emptyDigest"), ("empty", 53, "emptyDigest"),
    ("single", 117, "padding"), ("single", 4065, "footer"), ("single", 4096, "footer"),
    ("single", 4097, ""), ("single", 8192, "payload")]
  return .arr <| cases.map fun (layout, bytes, damage) =>
    let fields := [("layout", Json.str layout), ("bytes", Json.num bytes)] ++
      (if damage.isEmpty then [] else [("damage", Json.str damage)])
    let t := fixtureTail layout bytes damage
    let image := crash 1 .written false t
    match recover true image with
    | .reject => .obj (fields ++ [("reject", .bool true)])
    | .openAt n trim => .obj (fields ++ [("visibleGroups", .num n), ("trim", .bool trim)])

end AppendLog
