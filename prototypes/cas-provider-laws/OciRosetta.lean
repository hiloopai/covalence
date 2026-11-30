import ModelCheck

/-!
# OCI blob identity and the Rosetta digest map

`covalence_cas_oci::Rosetta` keeps OCI blobs byte for byte in a CAS keyed by
BLAKE3, and maps each OCI digest to the blob's raw BLAKE3 CID, size and media
type. A registry built on it serves the bytes a client pushed.

- A digest names its algorithm, SHA-256 or SHA-512, so the same bytes have
  one digest per algorithm and one CID.
- Ingest computes both hashes. It refuses bytes whose OCI digest is not the
  claimed one, and records the BLAKE3 CID it computed, never one supplied.
- Ingest of a digest already present is idempotent; the first media type
  stays.
- A read checks the bytes the CAS returns against the recorded CID, the
  requested digest and the recorded size. The CAS is untrusted: it may
  return anything.
- The reverse map sends a CID to the first digest it was ingested under.
  Later digests of the same bytes, such as a SHA-512 digest after a SHA-256
  one, and repeated ingests leave it alone (`ingest_reverse_first`).
- A tag names a present digest whose media type is an OCI or Docker
  manifest or index (`tag_manifest`); tagging a stored layer is refused.

Hashes are parameters. Theorems about lookups assume the hash they need is
collision-free and say so.
-/

namespace OciRosetta

/-- Blob bytes. -/
abbrev Bytes := List Nat

/-- The registered OCI digest algorithms. -/
inductive Alg where
  | sha256
  | sha512
  deriving DecidableEq, Repr

/-- An OCI digest: its algorithm and its value. -/
structure Digest where
  alg : Alg
  value : Nat
  deriving DecidableEq, Repr

/-- The hash functions: one per OCI digest algorithm, and the CAS's BLAKE3. -/
structure Hashes where
  sha : Alg → Bytes → Nat
  b3 : Bytes → Nat

/-- The digest of `b` with algorithm `a`. -/
def Hashes.digest (h : Hashes) (a : Alg) (b : Bytes) : Digest := ⟨a, h.sha a b⟩

/-- What the map records for a digest. -/
structure Entry where
  cid : Nat
  size : Nat
  media : String
  deriving DecidableEq, Repr

/-- The CAS, the digest map, its reverse and the tags. -/
structure Store where
  cas : Nat → Option Bytes
  index : Digest → Option Entry
  reverse : Nat → Option Digest
  tags : String → Option Digest

def Store.empty : Store := ⟨fun _ => none, fun _ => none, fun _ => none, fun _ => none⟩

/-- Why an operation was refused. -/
inductive Err where
  /-- The bytes do not have the requested or claimed OCI digest. -/
  | mismatch
  /-- The map has no entry for the digest or tag. -/
  | missing
  /-- The CAS has no bytes for the recorded CID. -/
  | missingBlock
  /-- The CAS returned bytes that do not hash to the recorded CID. -/
  | corrupt
  /-- The bytes have the wrong length. -/
  | size
  /-- A tag names a digest whose media type is not a manifest or index. -/
  | notManifest
  deriving DecidableEq, Repr

def upd {α β : Type} [DecidableEq α] (f : α → Option β) (a : α) (b : β) : α → Option β :=
  fun x => if x = a then some b else f x

/-- Point CID `c` at `d` unless it already has a digest. -/
def keepFirst (r : Nat → Option Digest) (c : Nat) (d : Digest) : Nat → Option Digest :=
  match r c with
  | some _ => r
  | none => upd r c d

theorem keepFirst_cases {r : Nat → Option Digest} {c c' : Nat} {d d' : Digest}
    (h : keepFirst r c d c' = some d') : r c' = some d' ∨ (c' = c ∧ d' = d ∧ r c = none) := by
  cases hn : r c with
  | some _ => simp only [keepFirst, hn] at h; exact .inl h
  | none =>
    simp only [keepFirst, hn, upd] at h
    split at h
    · cases h; exact .inr ⟨by assumption, rfl, rfl⟩
    · exact .inl h

theorem keepFirst_keeps {r : Nat → Option Digest} {c c' : Nat} {d d' : Digest}
    (h : r c' = some d') : keepFirst r c d c' = some d' := by
  cases hn : r c with
  | some _ => simp only [keepFirst, hn]; exact h
  | none =>
    simp only [keepFirst, hn, upd]
    split
    · rename_i hc; subst hc; rw [hn] at h; cases h
    · exact h

theorem keepFirst_at {r : Nat → Option Digest} {c : Nat} {d : Digest} :
    keepFirst r c d c = (r c).or (some d) := by
  cases hn : r c with
  | some _ => simp [keepFirst, hn]
  | none => simp [keepFirst, hn, upd]

theorem keepFirst_ne_none {r : Nat → Option Digest} {c c' : Nat} {d : Digest}
    (h : r c' ≠ none) : keepFirst r c d c' ≠ none := by
  cases hr : r c' with
  | none => exact absurd hr h
  | some d' => rw [keepFirst_keeps hr]; simp

/-- Store `b` under the claimed digest `d`. A new digest gets an entry, and
the reverse map gets `d` only if the CID has no digest yet. -/
def ingest (h : Hashes) (s : Store) (d : Digest) (b : Bytes) (media : String) :
    Except Err Store :=
  if h.digest d.alg b ≠ d then .error .mismatch
  else
    let cas := upd s.cas (h.b3 b) b
    match s.index d with
    | some _ => .ok ⟨cas, s.index, s.reverse, s.tags⟩
    | none =>
      .ok ⟨cas, upd s.index d ⟨h.b3 b, b.length, media⟩, keepFirst s.reverse (h.b3 b) d, s.tags⟩

/-- Read the bytes of digest `d`, checking every identity. -/
def read (h : Hashes) (s : Store) (d : Digest) : Except Err Bytes :=
  match s.index d with
  | none => .error .missing
  | some e => match s.cas e.cid with
    | none => .error .missingBlock
    | some b =>
      if h.b3 b ≠ e.cid then .error .corrupt
      else if h.digest d.alg b ≠ d then .error .mismatch
      else if b.length ≠ e.size then .error .size
      else .ok b

/-- The media types a tag may name: OCI and Docker image manifests, OCI
image indexes and Docker manifest lists, as `media_type::MANIFESTS`. -/
def manifestTypes : List String :=
  ["application/vnd.oci.image.manifest.v1+json", "application/vnd.oci.image.index.v1+json",
   "application/vnd.docker.distribution.manifest.v2+json",
   "application/vnd.docker.distribution.manifest.list.v2+json"]

/-- Point a tag at a present digest whose media type is a manifest or index. -/
def tag (s : Store) (t : String) (d : Digest) : Except Err Store :=
  match s.index d with
  | none => .error .missing
  | some e =>
    if e.media ∈ manifestTypes then .ok { s with tags := upd s.tags t d } else .error .notManifest

/-- Read the manifest a tag names. -/
def resolve (h : Hashes) (s : Store) (t : String) : Except Err (Digest × Bytes) :=
  match s.tags t with
  | none => .error .missing
  | some d => (read h s d).map (d, ·)

/-- Every entry was made from some bytes with that digest, CID and size; the
reverse map points only at entries with that CID; and every entry's CID has
a reverse digest. -/
def Inv (h : Hashes) (s : Store) : Prop :=
  (∀ d e, s.index d = some e → ∃ b, h.digest d.alg b = d ∧ h.b3 b = e.cid ∧ b.length = e.size) ∧
  (∀ c d, s.reverse c = some d → ∃ e, s.index d = some e ∧ e.cid = c) ∧
  (∀ d e, s.index d = some e → s.reverse e.cid ≠ none)

theorem inv_empty (h : Hashes) : Inv h Store.empty :=
  ⟨fun _ _ he => (by cases he), fun _ _ hr => (by cases hr), fun _ _ he => (by cases he)⟩

/-- Ingest refuses bytes that do not have the claimed digest. -/
theorem ingest_mismatch {h : Hashes} {s : Store} {d : Digest} {b : Bytes} {m : String}
    (hd : h.digest d.alg b ≠ d) : ingest h s d b m = .error .mismatch := by
  simp [ingest, hd]

theorem ingest_inv {h : Hashes} {s s' : Store} {d : Digest} {b : Bytes} {m : String}
    (hi : Inv h s) (hs : ingest h s d b m = .ok s') : Inv h s' := by
  obtain ⟨hi1, hi2, hi3⟩ := hi
  unfold ingest at hs
  split at hs
  · cases hs
  · rename_i hd
    have hd : h.digest d.alg b = d := by simpa using hd
    split at hs
    · cases hs; exact ⟨hi1, hi2, hi3⟩
    · rename_i hnone
      cases hs
      refine ⟨?_, ?_, ?_⟩
      · intro d' e he
        simp only [upd] at he
        split at he
        · rename_i hdd
          cases he; subst hdd; exact ⟨b, hd, rfl, rfl⟩
        · exact hi1 d' e he
      · intro c d' hr
        rcases keepFirst_cases hr with hr | ⟨rfl, rfl, -⟩
        · obtain ⟨e, he, hc⟩ := hi2 c d' hr
          have : d' ≠ d := by intro e'; subst e'; rw [hnone] at he; cases he
          exact ⟨e, by simp [upd, this, he], hc⟩
        · exact ⟨⟨h.b3 b, b.length, m⟩, by simp [upd], rfl⟩
      · intro d' e he
        simp only [upd] at he
        split at he
        · cases he
          simp [keepFirst_at]
        · exact keepFirst_ne_none (hi3 d' e he)

/-- A successful read returns bytes with the requested digest, the recorded
CID and the recorded size, whatever the CAS returned. -/
theorem read_sound {h : Hashes} {s : Store} {d : Digest} {b : Bytes} (hr : read h s d = .ok b) :
    h.digest d.alg b = d ∧ ∃ e, s.index d = some e ∧ h.b3 b = e.cid ∧ b.length = e.size := by
  unfold read at hr
  split at hr
  · cases hr
  · rename_i e he
    split at hr
    · cases hr
    · split at hr
      · cases hr
      · rename_i hc
        split at hr
        · cases hr
        · rename_i hs
          split at hr
          · cases hr
          · cases hr
            simp only [ne_eq, Decidable.not_not] at hc hs
            rename_i hl
            exact ⟨hs, e, he, hc, by simpa using hl⟩

/-- Each digest algorithm is collision-free. -/
def Hashes.shaInjective (h : Hashes) : Prop := ∀ a x y, h.sha a x = h.sha a y → x = y

theorem digest_bytes {h : Hashes} (hsha : h.shaInjective) {a : Alg} {x y : Bytes}
    (he : h.digest a x = h.digest a y) : x = y :=
  hsha a x y (by simpa [Hashes.digest] using he)

/-- Push then pull: after ingest, a read of the digest returns exactly the
pushed bytes, provided the CAS keeps what it was given until the read and
the digest's algorithm is collision-free. -/
theorem ingest_read {h : Hashes} {s s' : Store} {d : Digest} {b : Bytes} {m : String}
    (hsha : h.shaInjective) (hi : Inv h s)
    (hs : ingest h s d b m = .ok s') : read h s' d = .ok b := by
  unfold ingest at hs
  split at hs
  · cases hs
  · rename_i hd
    have hd : h.digest d.alg b = d := by simpa using hd
    split at hs
    · rename_i e he
      cases hs
      obtain ⟨b0, h0, hc, hl⟩ := hi.1 d e he
      have : b0 = b := digest_bytes hsha (h0.trans hd.symm)
      subst this
      simp [read, he, upd, ← hc, hd, hl]
    · cases hs
      simp [read, upd, hd]

/-- Lookup is injective within an algorithm: two digests of the same
algorithm never map to one CID, provided BLAKE3 is collision-free. -/
theorem index_injective {h : Hashes} {s : Store} (hi : Inv h s)
    (hb3 : ∀ x y, h.b3 x = h.b3 y → x = y) {d₁ d₂ : Digest} {e₁ e₂ : Entry}
    (h₁ : s.index d₁ = some e₁) (h₂ : s.index d₂ = some e₂) (hc : e₁.cid = e₂.cid)
    (ha : d₁.alg = d₂.alg) : d₁ = d₂ := by
  obtain ⟨b₁, hs₁, hc₁, -⟩ := hi.1 d₁ e₁ h₁
  obtain ⟨b₂, hs₂, hc₂, -⟩ := hi.1 d₂ e₂ h₂
  have : b₁ = b₂ := hb3 _ _ (by rw [hc₁, hc₂, hc])
  subst this
  rw [← hs₁, ← hs₂, ha]

/-- Across algorithms, digests that map to one CID are digests of the same
bytes, provided BLAKE3 is collision-free. -/
theorem index_same_bytes {h : Hashes} {s : Store} (hi : Inv h s)
    (hb3 : ∀ x y, h.b3 x = h.b3 y → x = y) {d₁ d₂ : Digest} {e₁ e₂ : Entry}
    (h₁ : s.index d₁ = some e₁) (h₂ : s.index d₂ = some e₂) (hc : e₁.cid = e₂.cid) :
    ∃ b, h.digest d₁.alg b = d₁ ∧ h.digest d₂.alg b = d₂ := by
  obtain ⟨b₁, hs₁, hc₁, -⟩ := hi.1 d₁ e₁ h₁
  obtain ⟨b₂, hs₂, hc₂, -⟩ := hi.1 d₂ e₂ h₂
  have : b₁ = b₂ := hb3 _ _ (by rw [hc₁, hc₂, hc])
  subst this
  exact ⟨b₁, hs₁, hs₂⟩

/-- The reverse map is sound: the digest it gives for a CID maps back to that CID. -/
theorem reverse_sound {h : Hashes} {s : Store} (hi : Inv h s) {c : Nat} {d : Digest}
    (hr : s.reverse c = some d) : ∃ e, s.index d = some e ∧ e.cid = c :=
  hi.2.1 c d hr

/-- The reverse map keeps the first digest: a successful ingest never changes
a CID's digest once it has one, whatever the algorithm or order. -/
theorem reverse_stable {h : Hashes} {s s' : Store} {d : Digest} {b : Bytes} {m : String}
    {c : Nat} {d₀ : Digest} (hr : s.reverse c = some d₀) (hs : ingest h s d b m = .ok s') :
    s'.reverse c = some d₀ := by
  unfold ingest at hs
  split at hs
  · cases hs
  · split at hs
    · cases hs; exact hr
    · cases hs
      exact keepFirst_keeps hr

/-- After a successful ingest, the CID of the bytes maps to the digest it had,
or to the ingested digest if it had none, provided the digest's algorithm is
collision-free. -/
theorem ingest_reverse_first {h : Hashes} {s s' : Store} {d : Digest} {b : Bytes} {m : String}
    (hsha : h.shaInjective) (hi : Inv h s) (hs : ingest h s d b m = .ok s') :
    s'.reverse (h.b3 b) = (s.reverse (h.b3 b)).or (some d) := by
  cases hr : s.reverse (h.b3 b) with
  | some d₀ => exact reverse_stable hr hs
  | none =>
    unfold ingest at hs
    split at hs
    · cases hs
    · rename_i hd
      have hd : h.digest d.alg b = d := by simpa using hd
      split at hs
      · rename_i e he
        obtain ⟨b0, h0, hc, -⟩ := hi.1 d e he
        have : b0 = b := digest_bytes hsha (h0.trans hd.symm)
        subst this
        have := hi.2.2 d e he
        rw [← hc, hr] at this
        exact absurd rfl this
      · cases hs
        simp [keepFirst_at, hr]

/-- A tag names only a stored manifest or index: a stored layer is refused. -/
theorem tag_manifest {s s' : Store} {t : String} {d : Digest} (h : tag s t d = .ok s') :
    ∃ e, s.index d = some e ∧ e.media ∈ manifestTypes := by
  unfold tag at h
  split at h
  · cases h
  · rename_i e he
    split at h
    · exact ⟨e, he, by assumption⟩
    · cases h

/-- Every tag names a stored manifest or index. -/
def TagInv (s : Store) : Prop :=
  ∀ t d, s.tags t = some d → ∃ e, s.index d = some e ∧ e.media ∈ manifestTypes

theorem tagInv_empty : TagInv Store.empty := fun _ _ h => by cases h

theorem tag_tagInv {s s' : Store} {t : String} {d : Digest} (hi : TagInv s)
    (h : tag s t d = .ok s') : TagInv s' := by
  obtain ⟨e, he, hm⟩ := tag_manifest h
  unfold tag at h
  rw [he] at h
  simp only [hm, ite_true, Except.ok.injEq] at h
  subst h
  intro t' d' ht
  simp only [upd] at ht
  split at ht
  · cases ht; exact ⟨e, he, hm⟩
  · exact hi t' d' ht

/-- Ingest only adds entries and keeps their media types, so tags stay on
manifests and indexes. -/
theorem ingest_tagInv {h : Hashes} {s s' : Store} {d : Digest} {b : Bytes} {m : String}
    (hi : TagInv s) (hs : ingest h s d b m = .ok s') : TagInv s' := by
  unfold ingest at hs
  split at hs
  · cases hs
  · split at hs
    · cases hs; exact hi
    · rename_i hnone
      cases hs
      intro t d' ht
      obtain ⟨e, he, hm⟩ := hi t d' ht
      have : d' ≠ d := by intro e'; subst e'; rw [hnone] at he; cases he
      exact ⟨e, by simp [upd, this, he], hm⟩

/-- A resolved tag returns bytes with the tagged digest. -/
theorem resolve_sound {h : Hashes} {s : Store} {t : String} {d : Digest} {b : Bytes}
    (hr : resolve h s t = .ok (d, b)) : s.tags t = some d ∧ h.digest d.alg b = d := by
  unfold resolve at hr
  split at hr
  · cases hr
  · rename_i d' hd
    cases hread : read h s d' with
    | error e => rw [hread] at hr; cases hr
    | ok b' =>
      rw [hread] at hr
      simp only [Except.map, Except.ok.injEq, Prod.mk.injEq] at hr
      obtain ⟨rfl, rfl⟩ := hr
      exact ⟨hd, (read_sound hread).1⟩

/-! ## Vectors

Blobs are labels. The vector generator hashes a label's characters with
injective toy hashes, one per algorithm; the Rust test hashes the label's
bytes with SHA-256, SHA-512 and BLAKE3. Only the outcomes are compared. -/

open ModelCheck.Json

def bytesOf (label : String) : Bytes := label.toList.map Char.toNat

def fold (seed : Nat) (b : Bytes) : Nat := b.foldl (fun a x => a * 1000 + x + 1) seed

def toy : Hashes :=
  ⟨fun | .sha256 => fold 1 | .sha512 => fold 3, fold 2⟩

def algText : Alg → String
  | .sha256 => "sha256"
  | .sha512 => "sha512"

/-- The digest of a label. -/
def digestOf (a : Alg) (label : String) : Digest := toy.digest a (bytesOf label)

/-- An operation in a vector script. -/
inductive Op where
  /-- Push the bytes of `blob`, claiming the `alg` digest of `claim`. -/
  | put (blob claim : String) (media : String) (alg : Alg := .sha256)
  /-- Pull the `alg` digest of `blob`. -/
  | get (blob : String) (alg : Alg := .sha256)
  /-- The CAS now returns the bytes of `with` for the CID of `blob`. -/
  | corrupt (blob with_ : String)
  /-- The CAS loses the bytes of `blob`. -/
  | lose (blob : String)
  /-- Tag the SHA-256 digest of `blob`. -/
  | tag (name blob : String)
  /-- Resolve a tag. -/
  | resolve (name : String)
  /-- The digest the CID of `blob` was first ingested under. -/
  | reverse (blob : String)

def errText : Err → String
  | .mismatch => "mismatch"
  | .missing => "missing"
  | .missingBlock => "missing-block"
  | .corrupt => "corrupt"
  | .size => "size"
  | .notManifest => "not-manifest"

/-- The label and algorithm of digest `d`, among `labels`. -/
def labelOf (labels : List String) (d : Digest) : ModelCheck.Json :=
  match labels.find? fun l => digestOf d.alg l == d with
  | some l => obj [("blob", str l), ("alg", str (algText d.alg))]
  | none => .null

def step (labels : List String) (s : Store) : Op → Store × ModelCheck.Json
  | .put blob claim media alg =>
    let fields := [("op", str "put"), ("blob", str blob), ("claim", str claim),
      ("alg", str (algText alg)), ("media", str media)]
    match ingest toy s (digestOf alg claim) (bytesOf blob) media with
    | .ok s' => (s', obj (fields ++ [("expect", str "ok")]))
    | .error e => (s, obj (fields ++ [("expect", str (errText e))]))
  | .get blob alg =>
    let r := read toy s (digestOf alg blob)
    (s, obj [("op", str "get"), ("blob", str blob), ("alg", str (algText alg)),
      ("expect", match r with
      | .ok b => str (if b = bytesOf blob then "ok" else "wrong")
      | .error e => str (errText e))])
  | .corrupt blob w =>
    (({ s with cas := upd s.cas (toy.b3 (bytesOf blob)) (bytesOf w) }),
      obj [("op", str "corrupt"), ("blob", str blob), ("with", str w)])
  | .lose blob =>
    (({ s with cas := fun c => if c = toy.b3 (bytesOf blob) then none else s.cas c }),
      obj [("op", str "lose"), ("blob", str blob)])
  | .tag name blob =>
    match tag s name (digestOf .sha256 blob) with
    | .ok s' => (s', obj [("op", str "tag"), ("name", str name), ("blob", str blob),
        ("expect", str "ok")])
    | .error e => (s, obj [("op", str "tag"), ("name", str name), ("blob", str blob),
        ("expect", str (errText e))])
  | .resolve name =>
    (s, obj [("op", str "resolve"), ("name", str name), ("expect", match resolve toy s name with
      | .ok (d, _) => labelOf labels d
      | .error e => str (errText e))])
  | .reverse blob =>
    (s, obj [("op", str "reverse"), ("blob", str blob),
      ("expect", ((s.reverse (toy.b3 (bytesOf blob))).map (labelOf labels)).getD .null)])

def run (labels : List String) : Store → List Op → List ModelCheck.Json
  | _, [] => []
  | s, op :: ops => let (s', j) := step labels s op; j :: run labels s' ops

def manifestMedia : String := "application/vnd.oci.image.manifest.v1+json"
def layerMedia : String := "application/vnd.oci.image.layer.v1.tar+gzip"
def indexMedia : String := "application/vnd.oci.image.index.v1+json"
def dockerListMedia : String := "application/vnd.docker.distribution.manifest.list.v2+json"

structure Script where
  name : String
  ops : List Op

def scripts : List Script := [
  ⟨"push-pull-round-trip", [.put "layer-a" "layer-a" layerMedia, .get "layer-a",
    .put "manifest-1" "manifest-1" manifestMedia, .get "manifest-1", .reverse "layer-a",
    .reverse "manifest-1"]⟩,
  ⟨"wrong-claim-is-refused", [.put "layer-a" "layer-b" layerMedia, .get "layer-a", .get "layer-b",
    .reverse "layer-a"]⟩,
  ⟨"missing-digest", [.get "layer-a", .reverse "layer-a"]⟩,
  ⟨"push-is-idempotent", [.put "layer-a" "layer-a" layerMedia, .put "layer-a" "layer-a" manifestMedia,
    .get "layer-a"]⟩,
  ⟨"corrupt-cas-is-detected", [.put "layer-a" "layer-a" layerMedia, .corrupt "layer-a" "layer-b",
    .get "layer-a"]⟩,
  ⟨"lost-block-is-reported", [.put "layer-a" "layer-a" layerMedia, .lose "layer-a", .get "layer-a"]⟩,
  ⟨"repush-repairs-lost-block", [.put "layer-a" "layer-a" layerMedia, .lose "layer-a",
    .put "layer-a" "layer-a" layerMedia, .get "layer-a"]⟩,
  ⟨"two-blobs-two-cids", [.put "layer-a" "layer-a" layerMedia, .put "layer-b" "layer-b" layerMedia,
    .reverse "layer-a", .reverse "layer-b", .get "layer-b"]⟩,
  ⟨"tag-resolves-manifest", [.put "manifest-1" "manifest-1" manifestMedia, .tag "latest" "manifest-1",
    .resolve "latest", .put "manifest-2" "manifest-2" manifestMedia, .tag "latest" "manifest-2",
    .resolve "latest"]⟩,
  ⟨"tag-needs-manifest", [.tag "latest" "manifest-1", .resolve "latest"]⟩,
  ⟨"tag-refuses-stored-layer", [.put "layer-a" "layer-a" layerMedia, .tag "latest" "layer-a",
    .resolve "latest", .put "manifest-1" "manifest-1" manifestMedia, .tag "latest" "manifest-1",
    .tag "latest" "layer-a", .resolve "latest"]⟩,
  ⟨"tag-accepts-docker-manifest-list", [.put "index-1" "index-1" dockerListMedia,
    .tag "v1" "index-1", .resolve "v1"]⟩,
  ⟨"tag-over-corrupt-manifest", [.put "index-1" "index-1" indexMedia, .tag "v1" "index-1",
    .corrupt "index-1" "index-2", .resolve "v1"]⟩,
  ⟨"reverse-keeps-first-algorithm", [.put "layer-a" "layer-a" layerMedia,
    .put "layer-a" "layer-a" layerMedia .sha512, .reverse "layer-a",
    .put "layer-a" "layer-a" layerMedia, .reverse "layer-a",
    .get "layer-a" .sha512, .get "layer-a"]⟩,
  ⟨"reverse-keeps-first-sha512", [.put "layer-b" "layer-b" layerMedia .sha512,
    .put "layer-b" "layer-b" layerMedia, .reverse "layer-b",
    .put "layer-b" "layer-b" layerMedia .sha512, .reverse "layer-b"]⟩,
  ⟨"sha512-wrong-claim-is-refused", [.put "layer-a" "layer-b" layerMedia .sha512,
    .get "layer-a" .sha512, .get "layer-b" .sha512, .reverse "layer-a"]⟩,
  ⟨"algorithms-are-separate-digests", [.put "layer-a" "layer-a" layerMedia,
    .get "layer-a" .sha512, .reverse "layer-a"]⟩
]

def labels : List String := ["layer-a", "layer-b", "manifest-1", "manifest-2", "index-1", "index-2"]

def document (_ : Nat) : ModelCheck.Json :=
  obj [("schema", num 1), ("model", str "OciRosetta"),
    ("scripts", arr (scripts.map fun sc =>
      obj [("name", str sc.name), ("ops", arr (run labels Store.empty sc.ops))]))]

end OciRosetta
