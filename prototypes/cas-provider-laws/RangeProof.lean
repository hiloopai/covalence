import RangeBlake3

/-! Bind opened chunks and the opened final chunk to the authentic BLAKE3 tree. -/

namespace RangeProof

open RangeBlake3

/-- Every opened chunk and branching position agrees with the corresponding authentic node. -/
inductive Agrees : Opening → Opening → Prop where
  | hidden (cv : Digest) (authentic : Opening) : Agrees (.hidden cv) authentic
  | chunk (index : Nat) (bytes : Bytes) : Agrees (.chunk index bytes) (.chunk index bytes)
  | parent {l r al ar : Opening} : Agrees l al → Agrees r ar →
      Agrees (.parent l r) (.parent al ar)

/-- Preconditions on BLAKE3 inputs, including the only possible root chunk counter. -/
def Valid : Opening → Bool → Prop
  | .hidden _, root => root = false
  | .chunk i bytes, root => i < 2^64 ∧ bytes.length ≤ 1024 ∧ (root = true → i = 0)
  | .parent left right, _ => Valid left false ∧ Valid right false

instance validDecidable : (o : Opening) → (root : Bool) → Decidable (Valid o root)
  | .hidden _, _ => inferInstanceAs (Decidable (_ = false))
  | .chunk .., _ => inferInstanceAs (Decidable (_ ∧ _ ∧ (_ → _)))
  | .parent l r, _ =>
    letI := validDecidable l false
    letI := validDecidable r false
    inferInstanceAs (Decidable (_ ∧ _))

/-- The concrete BLAKE3 invocation exposed at an open node. -/
def invocation : Opening → Option Invocation
  | .hidden _ => none
  | .chunk index data => some (.chunk index data)
  | .parent l r => some (.parent (l.digest false) (r.digest false))

/-- Distinct chunk-chain or parent inputs collide at a pair of corresponding open nodes. -/
inductive CollisionAt : Opening → Opening → Bool → Prop where
  | here {o a : Opening} {root : Bool} {x y : Invocation}
      (candidate : invocation o = some x) (authentic : invocation a = some y)
      (different : x ≠ y) (equalDigest : x.digest root = y.digest root) :
        CollisionAt o a root
  | left {l r al ar : Opening} {root : Bool} :
      CollisionAt l al false → CollisionAt (.parent l r) (.parent al ar) root
  | right {l r al ar : Opening} {root : Bool} :
      CollisionAt r ar false → CollisionAt (.parent l r) (.parent al ar) root

/-- A concrete invocation uses a legal chunk counter and width, or two complete CVs. -/
def ValidInvocation (root : Bool) : Invocation → Prop
  | .chunk index bytes => Valid (.chunk index bytes) root
  | .parent .. => True

private theorem valid_invocation {o : Opening} {root : Bool} {input : Invocation}
    (valid : Valid o root) (call : invocation o = some input) : ValidInvocation root input := by
  cases o with
  | hidden => simp [invocation] at call
  | chunk i bytes =>
    have eq := Option.some.inj call
    cases eq
    exact valid
  | parent l r =>
    have eq := Option.some.inj call
    cases eq
    trivial

/-- Recover two distinct legal inputs and their equal concrete BLAKE3 output. -/
theorem CollisionAt.witness {o a : Opening} {root : Bool} (conflict : CollisionAt o a root)
    (vo : Valid o root) (va : Valid a root) :
    ∃ (flag : Bool) (x y : Invocation), ValidInvocation flag x ∧ ValidInvocation flag y ∧
      x ≠ y ∧ x.digest flag = y.digest flag := by
  induction conflict with
  | @here _ _ root x y oc ac distinct equal =>
    exact ⟨root, x, y, valid_invocation vo oc, valid_invocation va ac, distinct, equal⟩
  | left _ ih => exact ih vo.1 va.1
  | right _ ih => exact ih vo.2 va.2

/-- A canonical tree never contains an unopened node. -/
def Full : Opening → Prop
  | .hidden _ => False
  | .chunk .. => True
  | .parent l r => Full l ∧ Full r

theorem agrees_or_collision_at {o a : Opening} {root : Bool}
    (hashes : o.digest root = a.digest root) (full : Full a) :
    Agrees o a ∨ CollisionAt o a root := by
  classical
  induction o generalizing a root with
  | hidden cv => exact .inl (.hidden cv a)
  | chunk i data =>
    cases a with
    | hidden => exact False.elim full
    | chunk j actual =>
      by_cases same : Invocation.chunk i data = Invocation.chunk j actual
      · cases same
        exact .inl (.chunk i data)
      · exact .inr (.here rfl rfl same hashes)
    | parent l r =>
      exact .inr (.here rfl rfl (by simp) hashes)
  | parent l r il ir =>
    cases a with
    | hidden => exact False.elim full
    | chunk j actual =>
      exact .inr (.here rfl rfl (by simp) hashes)
    | parent al ar =>
      let candidate := Invocation.parent (l.digest false) (r.digest false)
      let b := Invocation.parent (al.digest false) (ar.digest false)
      by_cases same : candidate = b
      · have ⟨hl, hr⟩ : l.digest false = al.digest false ∧
            r.digest false = ar.digest false := Invocation.parent.inj same
        rcases il hl full.1 with ml | c
        · rcases ir hr full.2 with mr | c
          · exact .inl (.parent ml mr)
          · exact .inr (.right c)
        · exact .inr (.left c)
      · exact .inr (.here rfl rfl same hashes)

def opened : Opening → List (Nat × Bytes)
  | .hidden _ => []
  | .chunk index data => [(index, data)]
  | .parent l r => opened l ++ opened r

def rightEnd : Opening → Option Nat
  | .hidden _ => none
  | .chunk index bytes => some (index * 1024 + bytes.length)
  | .parent _ r => rightEnd r

theorem Agrees.opened_subset {o a : Opening} (matchTree : Agrees o a) :
    ∀ c ∈ opened o, c ∈ opened a := by
  induction matchTree with
  | hidden => simp [opened]
  | chunk => exact fun _ h => h
  | parent _ _ il ir =>
    intro c h
    simp only [opened, List.mem_append] at h ⊢
    exact h.elim (fun hl => .inl (il _ hl)) (fun hr => .inr (ir _ hr))

theorem Agrees.authenticates_right_end {o a : Opening} {len : Nat} (matchTree : Agrees o a)
    (edge : rightEnd o = some len) : rightEnd a = some len := by
  induction matchTree with
  | hidden => simp [rightEnd] at edge
  | chunk => exact edge
  | parent _ _ _ ir => exact ir edge

def authentic (data : Bytes) : Opening :=
  (shape 0 (chunkCount data.length)).openAll (chunkAt data)

private theorem full_openAll (s : Shape) (get : Nat → Bytes) : Full (s.openAll get) := by
  induction s with
  | chunk => trivial
  | parent _ _ il ir => exact ⟨il, ir⟩

theorem full_authentic (data : Bytes) : Full (authentic data) := full_openAll _ _

private theorem valid_openAll (data : Bytes) (index count : Nat) (root : Bool)
    (bound : index + max 1 count ≤ 2^64) (rootIndex : root = true → index = 0) :
    Valid ((shape index count).openAll (chunkAt data)) root := by
  induction count using Nat.strongRecOn generalizing index root with
  | _ count ih =>
    rw [shape]
    split
    · exact ⟨by omega, by simp [chunkAt, Nat.min_le_left], rootIndex⟩
    · rename_i many
      have hpos := split_pos count
      have hlt := split_lt (count := count) (by omega)
      exact ⟨ih _ hlt index false (by omega) (by simp),
        ih _ (by omega) (index + split count) false (by omega) (by simp)⟩

def maxLen : Nat := 2^63 - 1

theorem valid_authentic {data : Bytes} (bound : data.length ≤ maxLen) :
    Valid (authentic data) true := by
  have enough : chunkCount data.length ≤ 2^64 := by
    unfold chunkCount maxLen at *
    omega
  apply valid_openAll
  · simp only [Nat.zero_add]
    have pos : 1 ≤ chunkCount data.length := Nat.le_max_left _ _
    omega
  · exact fun _ => rfl

private theorem openAll_chunk (s : Shape) (get : Nat → Bytes) (i : Nat) (bytes : Bytes)
    (member : (i, bytes) ∈ opened (s.openAll get)) : bytes = get i := by
  induction s with
  | chunk j =>
    simp [Shape.openAll, opened] at member
    rcases member with ⟨rfl, rfl⟩
    rfl
  | parent l r il ir =>
    rw [Shape.openAll, opened, List.mem_append] at member
    exact member.elim il ir

private theorem last_chunk (get : Nat → Bytes) (i count : Nat) :
    rightEnd ((shape i count).openAll get) =
      some ((i + count - 1) * 1024 + (get (i + count - 1)).length) ∨ count = 0 := by
  induction count using Nat.strongRecOn generalizing i with
  | _ count ih =>
    by_cases zero : count = 0
    · exact .inr zero
    left
    rw [shape]
    split
    · have eq : i + count - 1 = i := by omega
      simp [Shape.openAll, rightEnd, eq]
    · rename_i many
      have hpos := split_pos count
      have hlt := split_lt (count := count) (by omega)
      have h := ih (count - split count) (by omega) (i + split count)
      have mid : i + split count + (count - split count) - 1 = i + count - 1 := by omega
      simpa [Shape.openAll, rightEnd, mid, show count - split count ≠ 0 by omega] using h

theorem authentic_rightEnd (data : Bytes) : rightEnd (authentic data) = some data.length := by
  have countPos : 0 < chunkCount data.length := Nat.lt_of_lt_of_le (by decide) (Nat.le_max_left _ _)
  have h := (last_chunk (chunkAt data) 0 (chunkCount data.length)).resolve_right (by omega)
  simp only [Nat.zero_add] at h
  unfold authentic
  rw [h]
  congr 1
  simp only [chunkAt, List.length_take, List.length_drop, chunkCount]
  omega

private def byteAtChunk (chunks : List (Nat × Bytes)) (position : Nat) : Option UInt8 := do
  let (_, bytes) ← chunks.find? (fun c => c.1 == position / 1024)
  bytes[position % 1024]?

def byteAt (o : Opening) (position : Nat) : Option UInt8 := byteAtChunk (opened o) position

def extract (o : Opening) (start stop : Nat) : Option Bytes :=
  let chunks := opened o
  (List.range' start (stop - start)).mapM (byteAtChunk chunks)

private theorem authentic_byte {o : Opening} {data : Bytes} {position : Nat} {byte : UInt8}
    (agrees : Agrees o (authentic data)) (seen : byteAt o position = some byte) :
    data[position]? = some byte := by
  unfold byteAt byteAtChunk at seen
  cases h : (opened o).find? (fun c => c.1 == position / 1024) with
  | none => simp [h] at seen
  | some pair =>
    obtain ⟨index, bytes⟩ := pair
    have found := List.mem_of_find?_eq_some h
    have hi : index = position / 1024 := by
      have found := List.find?_some (p := fun c : Nat × Bytes => c.1 == position / 1024) h
      exact beq_iff_eq.mp found
    subst index
    have eq := openAll_chunk _ _ _ _ (agrees.opened_subset _ found)
    have small : position % 1024 < 1024 := Nat.mod_lt _ (by decide)
    simp [h, eq, chunkAt, List.getElem?_drop, small] at seen
    simpa [show position / 1024 * 1024 + position % 1024 = position by omega] using seen

private theorem mapM_agrees {α β : Type} {items : List α} {f g : α → Option β}
    (same : ∀ i b, f i = some b → g i = some b) {out : List β}
    (result : items.mapM f = some out) : items.mapM g = some out := by
  induction items generalizing out with
  | nil => simpa using result
  | cons i rest ih =>
    cases hf : f i with
    | none => simp [List.mapM_cons, hf] at result
    | some b =>
      cases hr : rest.mapM f with
      | none => simp [List.mapM_cons, hf, hr] at result
      | some tail =>
        simp [List.mapM_cons, hf, hr] at result
        simp [List.mapM_cons, same i b hf, ih hr, result]

private theorem mapM_index (data : Bytes) (start n : Nat) (bound : start + n ≤ data.length) :
    (List.range' start n).mapM (fun i => data[i]?) = some ((data.drop start).take n) := by
  induction n generalizing start with
  | zero => simp
  | succ n ih =>
    have h : start < data.length := by omega
    rw [List.range'_succ, List.mapM_cons, List.getElem?_eq_getElem h, ih (start + 1) (by omega),
      List.drop_eq_getElem_cons h, List.take_succ_cons]
    rfl

/-- Successful extraction releases the exact half-open interval of the authentic bytes. -/
theorem authentic_bytes {o : Opening} {data : Bytes} {start stop : Nat} {result : Bytes}
    (agrees : Agrees o (authentic data)) (ordered : start ≤ stop) (bound : stop ≤ data.length)
    (read : extract o start stop = some result) :
    result = (data.drop start).take (stop - start) := by
  have agree := mapM_agrees (fun i b h => authentic_byte agrees h) read
  rw [mapM_index data start (stop - start) (by omega)] at agree
  exact (Option.some.inj agree).symm

end RangeProof
