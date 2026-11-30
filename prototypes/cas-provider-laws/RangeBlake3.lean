import Std

/-!
The unkeyed, 32-byte BLAKE3 computation used by Bao. The compression and
left-complete tree are specified in *BLAKE3: one function, fast everywhere*,
sections 2.1–2.5. A chaining value and a root digest are both eight words,
with the ROOT flag and output counter applied only at the root.
-/

namespace RangeBlake3

abbrev Bytes := List UInt8
abbrev Digest := Vector UInt32 8

def iv : Digest :=
  #v[0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A,
   0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19]

def readWord (bytes : Bytes) (offset : Nat) : UInt32 :=
  (bytes.getD offset 0).toUInt32 ||| ((bytes.getD (offset + 1) 0).toUInt32 <<< 8) |||
  ((bytes.getD (offset + 2) 0).toUInt32 <<< 16) |||
  ((bytes.getD (offset + 3) 0).toUInt32 <<< 24)

def digestBytes (digest : Digest) : Bytes :=
  digest.toList.flatMap fun (word : UInt32) => [word.toUInt8, (word >>> 8).toUInt8,
    (word >>> 16).toUInt8, (word >>> 24).toUInt8]

private def mix (state : Array UInt32) (a b c d : Nat) (x y : UInt32) : Array UInt32 := Id.run do
  let mut v := state
  v := v.set! a (v[a]! + v[b]! + x)
  v := v.set! d (rotate (v[d]! ^^^ v[a]!) 16)
  v := v.set! c (v[c]! + v[d]!)
  v := v.set! b (rotate (v[b]! ^^^ v[c]!) 12)
  v := v.set! a (v[a]! + v[b]! + y)
  v := v.set! d (rotate (v[d]! ^^^ v[a]!) 8)
  v := v.set! c (v[c]! + v[d]!)
  return v.set! b (rotate (v[b]! ^^^ v[c]!) 7)
where
  rotate (word bits : UInt32) : UInt32 := (word >>> bits) ||| (word <<< (32 - bits))

private def round (state message : Array UInt32) : Array UInt32 :=
  let state := mix state 0 4 8 12 message[0]! message[1]!
  let state := mix state 1 5 9 13 message[2]! message[3]!
  let state := mix state 2 6 10 14 message[4]! message[5]!
  let state := mix state 3 7 11 15 message[6]! message[7]!
  let state := mix state 0 5 10 15 message[8]! message[9]!
  let state := mix state 1 6 11 12 message[10]! message[11]!
  let state := mix state 2 7 8 13 message[12]! message[13]!
  mix state 3 4 9 14 message[14]! message[15]!

/-- The first eight output words of the seven-round compression function. -/
def compress (cv : Digest) (message : List UInt32) (counter : UInt64) (length flags : UInt32) : Digest := Id.run do
  let mut state := (cv.toList ++ iv.toList.take 4 ++
    [counter.toUInt32, (counter >>> 32).toUInt32, length, flags]).toArray
  let mut words := message.toArray
  let permutation : Array Nat := #[2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8]
  for _ in [:7] do
    state := round state words
    words := permutation.map fun i => words[i]!
  return Vector.ofFn fun i => state[i.val]! ^^^ state[i.val + 8]!

private def chunkBlocks (counter : UInt64) (root : Bool) :
    Nat → Bool → Digest → Bytes → Digest
  | 0, first, cv, bytes =>
    let flags := (if first then 1 else 0) ||| 2 ||| (if root then 8 else 0)
    compress cv ((List.range 16).map fun i => readWord bytes (i * 4))
      (if root then 0 else counter) bytes.length.toUInt32 flags
  | n + 1, first, cv, bytes =>
    let cv := compress cv ((List.range 16).map fun i => readWord bytes (i * 4))
      counter 64 (if first then 1 else 0)
    chunkBlocks counter root n false cv (bytes.drop 64)

/-- Compute a chunk's chaining value, or its digest when it is the root. -/
def chunk (index : Nat) (bytes : Bytes) (root : Bool) : Digest :=
  chunkBlocks index.toUInt64 root ((bytes.length - 1) / 64) true iv bytes

/-- Compress two chaining values at a BLAKE3 parent. -/
def parent (left right : Digest) (root : Bool) : Digest :=
  compress iv (left.toList ++ right.toList) 0 64 (if root then 12 else 4)

/-- The distinct semantic inputs to the chunk chain and parent compression. -/
inductive Invocation where
  | chunk (index : Nat) (bytes : Bytes)
  | parent (left right : Digest)
  deriving DecidableEq

def Invocation.digest (input : Invocation) (root : Bool) : Digest :=
  match input with
  | .chunk index bytes => RangeBlake3.chunk index bytes root
  | .parent left right => RangeBlake3.parent left right root

/-- The largest power of two strictly below a count of at least two. -/
def split (count : Nat) : Nat := 2 ^ Nat.log2 (count - 1)

theorem split_pos (count : Nat) : 0 < split count := Nat.two_pow_pos _

theorem split_lt {count : Nat} (many : 2 ≤ count) : split count < count := by
  have h := Nat.log2_self_le (n := count - 1) (by omega)
  unfold split
  omega

inductive Shape where
  | chunk (index : Nat)
  | parent (left right : Shape)

def shape (index count : Nat) : Shape :=
  if _small : count ≤ 1 then .chunk index
  else .parent (shape index (split count)) (shape (index + split count) (count - split count))
termination_by count
decreasing_by
  · exact split_lt (by omega)
  · have := split_pos count; omega

def chunkCount (len : Nat) : Nat := max 1 ((len + 1023) / 1024)

def chunkAt (bytes : Bytes) (index : Nat) : Bytes :=
  (bytes.drop (index * 1024)).take 1024

/-- A tree opening. Hidden nodes carry only an already supplied chaining value. -/
inductive Opening where
  | hidden (digest : Digest)
  | chunk (index : Nat) (bytes : Bytes)
  | parent (left right : Opening)

def Opening.digest : Opening → Bool → Digest
  | .hidden digest, _ => digest
  | .chunk index bytes, root => RangeBlake3.chunk index bytes root
  | .parent left right, root => RangeBlake3.parent (left.digest false) (right.digest false) root

def Shape.openAll (shape : Shape) (data : Nat → Bytes) : Opening :=
  match shape with
  | .chunk index => .chunk index (data index)
  | .parent left right => .parent (left.openAll data) (right.openAll data)

/-- The default BLAKE3 hash on the left-complete tree of 1024-byte chunks. -/
def hash (data : Bytes) : Digest :=
  ((shape 0 (chunkCount data.length)).openAll (chunkAt data)).digest true

end RangeBlake3
