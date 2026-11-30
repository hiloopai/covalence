import ModelCheck

/-!
# OCI v1 platform selection

Selecting one image manifest for an exact `(os, architecture, variant)` from an
OCI image index or a Docker manifest list. This is the rule of
`covalence_oci_spec::Index::select`, which `covalence_cas_oci::import_platform`
uses before it fetches anything below the index.

- An entry is *skipped* when it is an attestation manifest
  (`vnd.docker.reference.type = attestation-manifest`) or its platform is
  `unknown/unknown`. An entry without a platform is never a candidate.
- A *candidate* is an entry that is not skipped and whose platform triple
  equals the target. `os.version` and `os.features` are not compared.
- The first candidate is selected. Every other candidate must be an alias:
  the same digest, size and media type. Otherwise selection is ambiguous.
- Only the selected entry is checked: it must be an image manifest (OCI or
  Docker schema 2), its digest algorithm must be registered, and its size
  must be within the bound. Non-selected entries are never inspected, so a
  Windows entry, a nested index or an oversized blob for another platform
  cannot make selection fail.

Digests are labels here: the model compares them for equality only.
-/

namespace OciPlatform

/-- An `(os, architecture, variant)` triple. -/
structure Platform where
  os : String
  arch : String
  variant : Option String
  deriving DecidableEq, Repr

/-- Descriptor media types, as far as selection distinguishes them. -/
inductive Media where
  | ociManifest
  | dockerManifest
  | ociIndex
  | dockerList
  | other
  deriving DecidableEq, Repr

/-- Image manifests are the only selectable media types. -/
def Media.isManifest : Media → Bool
  | .ociManifest | .dockerManifest => true
  | _ => false

/-- An index entry: its media type, platform, attestation marker, digest label,
whether the digest algorithm is registered, and declared size. -/
structure Entry where
  media : Media
  platform : Option Platform
  attestation : Bool
  digest : String
  registered : Bool
  size : Nat
  deriving DecidableEq, Repr

/-- Why selection failed. -/
inductive Err where
  | notFound
  | ambiguous
  | unsupported
  | digest
  | limit
  deriving DecidableEq, Repr

/-- `unknown/unknown`, the platform BuildKit gives attestation manifests. -/
def Platform.unknown (p : Platform) : Bool := p.os == "unknown" && p.arch == "unknown"

/-- Entries selection never considers. -/
def skipped (e : Entry) : Bool := e.attestation || e.platform.any Platform.unknown

/-- Entries that name the target platform. -/
def candidate (t : Platform) (e : Entry) : Bool := !skipped e && e.platform == some t

/-- Another candidate is an alias of the selected one. -/
def alias (e x : Entry) : Bool := x.digest == e.digest && x.size == e.size && x.media == e.media

/-- Checks made on the selected entry only. -/
def admit (max : Nat) (e : Entry) : Except Err Entry :=
  if !e.media.isManifest then .error .unsupported
  else if !e.registered then .error .digest
  else if max < e.size then .error .limit
  else .ok e

/-- Select the manifest for `t`, bounding the selected manifest by `max` bytes. -/
def select (t : Platform) (max : Nat) (es : List Entry) : Except Err Entry :=
  match es.filter (candidate t) with
  | [] => .error .notFound
  | e :: rest => if rest.all (alias e) then admit max e else .error .ambiguous

/-- Selection depends only on the candidates. -/
theorem select_candidates (t : Platform) (max : Nat) (es : List Entry) :
    select t max es = select t max (es.filter (candidate t)) := by
  simp only [select, List.filter_filter, Bool.and_self]

/-- Removing a non-candidate entry (an attestation manifest, another platform,
including a Docker Windows entry, or any entry for another platform whatever
its size or media type) does not change the result. -/
theorem select_skip (t : Platform) (max : Nat) (l₁ l₂ : List Entry) (e : Entry)
    (h : candidate t e = false) :
    select t max (l₁ ++ e :: l₂) = select t max (l₁ ++ l₂) := by
  simp only [select, List.filter_append, List.filter_cons, h]
  rfl

theorem admit_ok {max : Nat} {e e' : Entry} (h : admit max e = .ok e') :
    e' = e ∧ e.media.isManifest = true ∧ e.registered = true ∧ e.size ≤ max := by
  unfold admit at h
  split at h
  · cases h
  · split at h
    · cases h
    · split at h
      · cases h
      · cases h
        refine ⟨rfl, ?_, ?_, ?_⟩ <;> simp_all <;> omega

/-- A selected entry is the first candidate, is in the index, is an image
manifest with a registered digest, and is within the bound. -/
theorem select_sound {t : Platform} {max : Nat} {es : List Entry} {e : Entry}
    (h : select t max es = .ok e) :
    (es.filter (candidate t)).head? = some e ∧ e ∈ es ∧ candidate t e = true ∧
      e.media.isManifest = true ∧ e.registered = true ∧ e.size ≤ max := by
  unfold select at h
  generalize hf : es.filter (candidate t) = cs at h
  cases cs with
  | nil => cases h
  | cons first rest =>
    simp only at h
    split at h
    · obtain ⟨he, hm, hr, hs⟩ := admit_ok h
      subst he
      have hmem : e ∈ es.filter (candidate t) := by rw [hf]; exact List.mem_cons_self
      have := List.mem_filter.1 hmem
      exact ⟨rfl, this.1, this.2, hm, hr, hs⟩
    · cases h

/-- Every candidate agrees with the selected entry on digest, size and media
type: first-match selection is deterministic. -/
theorem select_unique {t : Platform} {max : Nat} {es : List Entry} {e x : Entry}
    (h : select t max es = .ok e) (hx : x ∈ es) (hc : candidate t x = true) :
    x.digest = e.digest ∧ x.size = e.size ∧ x.media = e.media := by
  have hmem : x ∈ es.filter (candidate t) := List.mem_filter.2 ⟨hx, hc⟩
  unfold select at h
  generalize hf : es.filter (candidate t) = cs at h hmem
  cases cs with
  | nil => cases h
  | cons first rest =>
    simp only at h
    split at h
    · rename_i hall
      obtain ⟨he, -⟩ := admit_ok h
      subst he
      cases hmem with
      | head => exact ⟨rfl, rfl, rfl⟩
      | tail _ hmem =>
        have := List.all_eq_true.1 hall x hmem
        simp only [alias, Bool.and_eq_true, beq_iff_eq] at this
        exact ⟨this.1.1, this.1.2, this.2⟩
    · cases h

/-- Attestation manifests and `unknown/unknown` entries are never selected. -/
theorem select_not_skipped {t : Platform} {max : Nat} {es : List Entry} {e : Entry}
    (h : select t max es = .ok e) : skipped e = false := by
  have := (select_sound h).2.2.1
  simp only [candidate, Bool.and_eq_true, Bool.not_eq_true'] at this
  exact this.1

/-- A unique candidate that passes the checks is selected. -/
theorem select_complete {t : Platform} {max : Nat} {es : List Entry} {e : Entry}
    (h : es.filter (candidate t) = [e]) (hm : e.media.isManifest = true)
    (hr : e.registered = true) (hs : e.size ≤ max) : select t max es = .ok e := by
  simp [select, h, admit, hm, hr]
  omega

/-! ## Vectors -/

open ModelCheck.Json

def mediaText : Media → String
  | .ociManifest => "application/vnd.oci.image.manifest.v1+json"
  | .dockerManifest => "application/vnd.docker.distribution.manifest.v2+json"
  | .ociIndex => "application/vnd.oci.image.index.v1+json"
  | .dockerList => "application/vnd.docker.distribution.manifest.list.v2+json"
  | .other => "application/vnd.in-toto+json"

def errText : Err → String
  | .notFound => "not-found"
  | .ambiguous => "ambiguous"
  | .unsupported => "unsupported"
  | .digest => "digest"
  | .limit => "limit"

def platformJson (p : Platform) : ModelCheck.Json :=
  obj ([("os", str p.os), ("architecture", str p.arch)] ++
    (p.variant.map (fun v => [("variant", str v)])).getD [])

def entryJson (e : Entry) : ModelCheck.Json :=
  obj [("mediaType", str (mediaText e.media)),
    ("platform", (e.platform.map platformJson).getD .null),
    ("attestation", bool e.attestation), ("digest", str e.digest),
    ("registered", bool e.registered), ("size", num e.size)]

def linux (arch : String) (variant : Option String := none) : Platform := ⟨"linux", arch, variant⟩
def unknownP : Platform := ⟨"unknown", "unknown", none⟩
def windows : Platform := ⟨"windows", "amd64", none⟩

def image (media : Media) (p : Platform) (d : String) (size : Nat := 1000) : Entry :=
  ⟨media, some p, false, d, true, size⟩
def attest (d : String) : Entry := ⟨.ociManifest, some unknownP, true, d, true, 800⟩

structure Case where
  name : String
  target : Platform
  max : Nat
  entries : List Entry

def caseJson (c : Case) : ModelCheck.Json :=
  let result := match select c.target c.max c.entries with
    | .ok _ => obj [("selected", num ((c.entries.findIdx? (candidate c.target)).getD 0))]
    | .error e => obj [("error", str (errText e))]
  obj [("name", str c.name), ("target", platformJson c.target), ("max", num c.max),
    ("entries", arr (c.entries.map entryJson)), ("expect", result)]

def cases : List Case := [
  ⟨"oci-index-amd64-skips-attestations", linux "amd64", 4096,
    [image .ociManifest (linux "amd64") "amd64", image .ociManifest (linux "arm64" "v8") "arm64",
     attest "att-amd64", attest "att-arm64"]⟩,
  ⟨"oci-index-arm64-v8", linux "arm64" "v8", 4096,
    [image .ociManifest (linux "amd64") "amd64", image .ociManifest (linux "arm64" "v8") "arm64",
     attest "att-amd64"]⟩,
  ⟨"variant-is-exact", linux "arm64", 4096,
    [image .ociManifest (linux "amd64") "amd64", image .ociManifest (linux "arm64" "v8") "arm64"]⟩,
  ⟨"arm-v7-among-variants", linux "arm" "v7", 4096,
    [image .dockerManifest (linux "arm" "v5") "armv5", image .dockerManifest (linux "arm" "v7") "armv7",
     image .dockerManifest (linux "arm" "v6") "armv6"]⟩,
  ⟨"docker-list-skips-windows", linux "amd64", 4096,
    [image .dockerManifest windows "win-ltsc2019", image .dockerManifest windows "win-ltsc2022",
     image .dockerManifest (linux "amd64") "amd64"]⟩,
  ⟨"attestation-first-is-skipped", linux "amd64", 4096,
    [attest "att-amd64", image .ociManifest (linux "amd64") "amd64"]⟩,
  ⟨"attestation-marker-on-platform-entry", linux "amd64", 4096,
    [⟨.ociManifest, some (linux "amd64"), true, "marked", true, 800⟩,
     image .ociManifest (linux "amd64") "amd64"]⟩,
  ⟨"unknown-target-matches-nothing", unknownP, 4096, [attest "att-amd64"]⟩,
  ⟨"not-found", linux "s390x", 4096,
    [image .ociManifest (linux "amd64") "amd64", attest "att-amd64"]⟩,
  ⟨"empty-index", linux "amd64", 4096, []⟩,
  ⟨"platformless-entry-is-not-a-candidate", linux "amd64", 4096,
    [⟨.ociManifest, none, false, "bare", true, 10⟩]⟩,
  ⟨"alias-is-not-ambiguous", linux "amd64", 4096,
    [image .ociManifest (linux "amd64") "amd64", image .ociManifest (linux "arm64" "v8") "arm64",
     image .ociManifest (linux "amd64") "amd64"]⟩,
  ⟨"two-manifests-are-ambiguous", linux "amd64", 4096,
    [image .ociManifest (linux "amd64") "amd64", image .ociManifest (linux "amd64") "amd64-b"]⟩,
  ⟨"alias-with-other-size-is-ambiguous", linux "amd64", 4096,
    [image .ociManifest (linux "amd64") "amd64", image .ociManifest (linux "amd64") "amd64" 1001]⟩,
  ⟨"selected-over-limit", linux "amd64", 999,
    [image .ociManifest (linux "amd64") "amd64"]⟩,
  ⟨"limit-is-inclusive", linux "amd64", 1000,
    [image .ociManifest (linux "amd64") "amd64"]⟩,
  ⟨"unselected-over-limit-is-ignored", linux "amd64", 4096,
    [image .ociManifest (linux "arm64" "v8") "huge" 1000000000, image .ociManifest (linux "amd64") "amd64"]⟩,
  ⟨"unselected-index-is-ignored", linux "amd64", 4096,
    [image .ociIndex (linux "arm64" "v8") "nested", image .ociManifest (linux "amd64") "amd64"]⟩,
  ⟨"selected-index-is-unsupported", linux "amd64", 4096,
    [image .ociIndex (linux "amd64") "nested"]⟩,
  ⟨"selected-manifest-list-is-unsupported", linux "amd64", 4096,
    [image .dockerList (linux "amd64") "nested"]⟩,
  ⟨"selected-unregistered-digest", linux "amd64", 4096,
    [⟨.ociManifest, some (linux "amd64"), false, "amd64", false, 1000⟩]⟩,
  ⟨"unselected-unregistered-digest-is-ignored", linux "amd64", 4096,
    [⟨.ociManifest, some (linux "arm64" "v8"), false, "arm64", false, 1000⟩,
     image .ociManifest (linux "amd64") "amd64"]⟩,
  ⟨"docker-manifest-in-oci-index", linux "amd64", 4096,
    [image .dockerManifest (linux "amd64") "amd64"]⟩
]

def document (_ : Nat) : ModelCheck.Json :=
  obj [("schema", num 1), ("model", str "OciPlatform"), ("cases", arr (cases.map caseJson))]

end OciPlatform
