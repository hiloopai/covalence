import Std

/-!
# Repository authority and verified HTTP observations

Digests, repositories and tag names are abstract identifiers. A CAS read
supplies the observed digest and a native verification verdict for the same
bytes. The socket, hashing algorithms, and SQLite transaction implementation
are outside this model. State returned from a failed operation is unchanged.
-/

namespace RegistryServe

abbrev Repo := Nat
abbrev Digest := Nat
abbrev Tag := Nat

inductive Grant where
  | unauthenticated
  | denied
  | allowed
  deriving DecidableEq, Repr

def rejection : Grant → Option Nat
  | .unauthenticated => some 401
  | .denied => some 403
  | .allowed => none

structure Member where
  repo : Repo
  digest : Digest
  manifest : Bool := false
  deriving DecidableEq, Repr

structure Fact where
  key : Digest
  observedDigest : Digest
  size : Nat
  bytes : List Nat
  nativeValid : Bool := true
  deriving DecidableEq, Repr

def Fact.checked (fact : Fact) : Bool :=
  fact.nativeValid && decide (fact.key = fact.observedDigest ∧ fact.size = fact.bytes.length)

structure Manifest where
  repo : Repo
  digest : Digest
  subject : Option Digest := none
  artifact : Option Nat := none
  deriving DecidableEq, Repr

structure TagRef where
  repo : Repo
  tag : Tag
  digest : Option Digest
  version : Nat
  deriving DecidableEq, Repr

structure State where
  facts : List Fact := []
  members : List Member := []
  manifests : List Manifest := []
  tags : List TagRef := []
  epoch : Nat := 0
  sessions : List Repo := []
  deriving DecidableEq, Repr

structure ReadReply where
  status : Nat
  bytes : List Nat := []
  digest : Option Digest := none
  deriving DecidableEq, Repr

def readObject (s : State) (grant : Grant) (member : Member) (head : Bool)
    (range : Option (Nat × Nat)) : ReadReply :=
  match rejection grant with
  | some status => { status }
  | none =>
    if member ∈ s.members then
      match s.facts.find? (fun fact => decide (fact.key = member.digest)) with
      | none => { status := 500 }
      | some fact =>
        if fact.checked then
          match if head ∨ member.manifest then none else range with
          | none => ⟨200, if head then [] else fact.bytes, some fact.key⟩
          | some (first, last) =>
            if first ≤ last ∧ first < fact.size then
              ⟨206, (fact.bytes.drop first).take (last + 1 - first), none⟩
            else { status := 416 }
        else { status := 500 }
    else { status := 404 }

def mount (s : State) (push pull : Grant) (dest : Repo) (source : Option Repo)
    (digest : Digest) : Nat × State :=
  match rejection push with
  | some status => (status, s)
  | none =>
    if pull = .allowed ∧ ∃ src ∈ source.toList, ⟨src, digest, false⟩ ∈ s.members then
      (201, { s with members := ⟨dest, digest, false⟩ :: s.members })
    else (202, { s with sessions := dest :: s.sessions })

def tagVersion (s : State) (repo : Repo) (tag : Tag) : Option Nat :=
  (s.tags.find? (fun use => decide (use.repo = repo ∧ use.tag = tag))).map (·.version)

def upload (s : State) (grant : Grant) (repo : Repo) (fact : Fact) : Nat × State :=
  match rejection grant with
  | some status => (status, s)
  | none =>
    if fact.checked then
      (201, { s with facts := fact :: s.facts, members := ⟨repo, fact.key, false⟩ :: s.members })
    else (400, s)

def publish (s : State) (grant : Grant) (repo : Repo) (tag : Tag)
    (expected : Option Nat) (fact : Fact) (required : List Member) : Nat × State :=
  match rejection grant with
  | some status => (status, s)
  | none =>
    if tagVersion s repo tag ≠ expected then (409, s)
    else if !fact.checked || !(required.all fun child => decide (child.repo = repo ∧ child ∈ s.members)) then
      (400, s)
    else
      let next := s.epoch + 1
      (201, { s with
        facts := fact :: s.facts
        members := ⟨repo, fact.key, true⟩ :: s.members
        tags := ⟨repo, tag, some fact.key, next⟩ ::
          s.tags.filter (fun old => !decide (old.repo = repo ∧ old.tag = tag))
        epoch := next })

def erase (s : State) (grant : Grant) (member : Member) : Nat × State :=
  match rejection grant with
  | some status => (status, s)
  | none =>
    if member ∈ s.members then
      let manifestMatch := fun repo digest => member.manifest &&
        decide (member.repo = repo ∧ member.digest = digest)
      (202, { s with
        members := s.members.filter (fun item => decide (item ≠ member))
        manifests := s.manifests.filter (fun item => !manifestMatch item.repo item.digest)
        tags := s.tags.map (fun item =>
          if item.digest.isSome && manifestMatch item.repo (item.digest.getD 0) then
            { item with digest := none, version := s.epoch + 1 } else item)
        epoch := s.epoch + 1 })
    else (404, s)

def eraseTag (s : State) (grant : Grant) (repo : Repo) (tag : Tag) : Nat × State :=
  match rejection grant with
  | some status => (status, s)
  | none =>
    if s.tags.any (fun old => decide (old.repo = repo ∧ old.tag = tag) && old.digest.isSome) then
      (202, { s with epoch := s.epoch + 1, tags := ⟨repo, tag, none, s.epoch + 1⟩ ::
        s.tags.filter (fun old => !decide (old.repo = repo ∧ old.tag = tag)) })
    else (404, s)

def tags (s : State) (grant : Grant) (repo : Repo) : Nat × List Tag :=
  match rejection grant with
  | some status => (status, [])
  | none =>
    if s.members.any (fun member => decide (member.repo = repo)) then
      (200, ((s.tags.filter (fun tag => decide (tag.repo = repo) && tag.digest.isSome)).map (·.tag)).mergeSort (· ≤ ·))
    else (404, [])

def referrers (s : State) (grant : Grant) (repo : Repo) (subject : Option Digest)
    (artifact : Option Nat) : Nat × List Digest :=
  match rejection grant with
  | some status => (status, [])
  | none =>
    match subject with
    | none => (400, [])
    | some wanted => (200, (s.manifests.filter fun item =>
        decide (item.repo = repo ∧ item.subject = some wanted ∧
          (artifact = none ∨ item.artifact = artifact) ∧
          (⟨repo, item.digest, true⟩ : Member) ∈ s.members)).map (·.digest))

theorem denied_read_hides_state (s t : State) (grant : Grant) (member : Member)
    (head : Bool) (range : Option (Nat × Nat)) (denied : grant ≠ .allowed) :
    readObject s grant member head range = readObject t grant member head range := by
  cases grant <;> simp_all [readObject, rejection]

theorem absent_is_scoped (s : State) (member : Member) (head : Bool)
    (range : Option (Nat × Nat)) (absent : member ∉ s.members) :
    readObject s .allowed member head range = { status := 404 } := by
  simp [readObject, rejection, absent]

theorem full_body_sound (s : State) (member : Member) (reply : ReadReply)
    (sent : readObject s .allowed member false none = reply) (ok : reply.status = 200) :
    member ∈ s.members ∧ ∃ fact ∈ s.facts, fact.key = member.digest ∧
      fact.nativeValid = true ∧ fact.observedDigest = member.digest ∧
      reply.bytes.length = fact.size ∧ reply.bytes = fact.bytes ∧ reply.digest = some fact.key := by
  classical
  by_cases hm : member ∈ s.members
  · cases hf : s.facts.find? (fun fact => decide (fact.key = member.digest)) with
    | none => simp [readObject, rejection, hm, hf, ← sent] at ok
    | some fact =>
      by_cases checked : fact.checked = true
      · have found := List.find?_some hf
        have occurrence := List.mem_of_find?_eq_some hf
        have key : fact.key = member.digest := by simpa using found
        rcases (show fact.nativeValid = true ∧ fact.key = fact.observedDigest ∧
          fact.size = fact.bytes.length by simpa [Fact.checked] using checked) with ⟨native, digest, len⟩
        refine ⟨hm, fact, occurrence, key, native, digest.symm.trans key, ?_⟩
        rw [← sent]
        simp [readObject, rejection, hm, hf, checked, len]
      · have no : fact.checked = false := by cases h : fact.checked <;> simp_all
        simp [readObject, rejection, hm, hf, no, ← sent] at ok
  · simp [readObject, rejection, hm, ← sent] at ok

theorem verified_slice (s : State) (member : Member) (first last : Nat) (reply : ReadReply)
    (blob : member.manifest = false)
    (sent : readObject s .allowed member false (some (first, last)) = reply)
    (ok : reply.status = 206) :
    member ∈ s.members ∧ ∃ fact ∈ s.facts, fact.key = member.digest ∧ fact.checked = true ∧
      reply.bytes = (fact.bytes.drop first).take (last + 1 - first) ∧ reply.digest = none := by
  classical
  by_cases hm : member ∈ s.members
  · cases hf : s.facts.find? (fun fact => decide (fact.key = member.digest)) with
    | none => simp [readObject, rejection, hm, hf, ← sent] at ok
    | some fact =>
      by_cases checked : fact.checked = true
      · by_cases range : first ≤ last ∧ first < fact.size
        · have key : fact.key = member.digest := by simpa using List.find?_some hf
          refine ⟨hm, fact, List.mem_of_find?_eq_some hf, key, checked, ?_⟩
          rw [← sent]
          simp [readObject, rejection, hm, hf, checked, range, blob]
        · simp [readObject, rejection, hm, hf, checked, range, blob, ← sent] at ok
      · have no : fact.checked = false := by cases h : fact.checked <;> simp_all
        simp [readObject, rejection, hm, hf, no, ← sent] at ok
  · simp [readObject, rejection, hm, ← sent] at ok

theorem denied_mount_preserves_everything (s : State) (push pull : Grant) (dest : Repo)
    (src : Option Repo) (digest : Digest) (denied : push ≠ .allowed) :
    (mount s push pull dest src digest).2 = s := by
  cases push <;> simp_all [mount, rejection]

theorem unauthorized_source_fallback (s : State) (pull : Grant) (dest : Repo)
    (src : Option Repo) (digest : Digest) (denied : pull ≠ .allowed) :
    mount s .allowed pull dest src digest = (202, { s with sessions := dest :: s.sessions }) := by
  simp [mount, rejection, denied]

theorem missing_source_fallback (s : State) (pull : Grant) (dest : Repo)
    (digest : Digest) :
    mount s .allowed pull dest none digest = (202, { s with sessions := dest :: s.sessions }) := by
  simp [mount, rejection]

theorem mount_requires_source_membership (s : State) (pull : Grant) (dest : Repo)
    (src : Option Repo) (digest : Digest) (accepted : (mount s .allowed pull dest src digest).1 = 201) :
    pull = .allowed ∧ ∃ repo ∈ src.toList, ⟨repo, digest, false⟩ ∈ s.members := by
  unfold mount at accepted
  simp only [rejection] at accepted
  split at accepted <;> simp_all

theorem denied_mutation_preserves_state (s : State) (grant : Grant) (repo : Repo)
    (member : Member) (tag : Tag) (expected : Option Nat) (fact : Fact) (required : List Member)
    (status : Nat) (denied : rejection grant = some status) :
    upload s grant repo fact = (status, s) ∧
    publish s grant repo tag expected fact required = (status, s) ∧
    erase s grant member = (status, s) ∧ eraseTag s grant repo tag = (status, s) := by
  simp [upload, publish, erase, eraseTag, denied]

theorem invalid_upload_rolls_back (s : State) (repo : Repo) (fact : Fact)
    (invalid : fact.key ≠ fact.observedDigest ∨ fact.size ≠ fact.bytes.length) :
    upload s .allowed repo fact = (400, s) := by
  rcases invalid with badDigest | badSize <;> simp [upload, rejection, Fact.checked, *]

theorem upload_read_round_trip (s : State) (repo : Repo) (fact : Fact) (next : State)
    (accepted : upload s .allowed repo fact = (201, next)) :
    readObject next .allowed ⟨repo, fact.key, false⟩ false none =
      ⟨200, fact.bytes, some fact.key⟩ := by
  cases checked : fact.checked with
  | false => simp [upload, rejection, checked] at accepted
  | true =>
    simp [upload, rejection, checked] at accepted
    simp [← accepted, readObject, rejection, checked]

theorem stale_tag_rolls_back (s : State) (repo : Repo) (tag : Tag) (expected : Option Nat)
    (fact : Fact) (required : List Member) (stale : tagVersion s repo tag ≠ expected) :
    publish s .allowed repo tag expected fact required = (409, s) := by
  simp [publish, rejection, stale]

theorem accepted_tag_binds_verified_member (s : State) (repo : Repo) (tag : Tag)
    (expected : Option Nat) (fact : Fact) (required : List Member) (next : State)
    (accepted : publish s .allowed repo tag expected fact required = (201, next)) :
    fact.checked = true ∧ (⟨repo, fact.key, true⟩ : Member) ∈ next.members ∧
      tagVersion next repo tag = some (s.epoch + 1) := by
  unfold publish at accepted
  simp only [rejection] at accepted
  split at accepted
  · simp at accepted
  · split at accepted
    · simp at accepted
    · rename_i good
      have verified : fact.checked = true := by
        cases c : fact.checked <;> simp_all
      refine ⟨verified, ?_⟩
      rw [← (Prod.mk.inj accepted).2]
      simp [tagVersion]

theorem competing_tag_writer_rolls_back (s winner : State) (repo : Repo) (tag : Tag)
    (first second : Fact) (firstChildren secondChildren : List Member)
    (fresh : tagVersion s repo tag ≠ some (s.epoch + 1))
    (committed : publish s .allowed repo tag (tagVersion s repo tag) first firstChildren =
      (201, winner)) :
    publish winner .allowed repo tag (tagVersion s repo tag) second secondChildren =
      (409, winner) := by
  have advanced := (accepted_tag_binds_verified_member s repo tag _ first firstChildren
    winner committed).2.2
  exact stale_tag_rolls_back winner repo tag _ second secondChildren
    (fun eq => fresh (eq.symm.trans advanced))

theorem deleted_tag_has_fresh_version (s : State) (repo : Repo) (tag : Tag)
    (next : State) (deleted : eraseTag s .allowed repo tag = (202, next)) :
    tagVersion next repo tag = some (s.epoch + 1) ∧ next.members = s.members ∧ next.facts = s.facts := by
  unfold eraseTag at deleted
  simp only [rejection] at deleted
  split at deleted
  · rw [← (Prod.mk.inj deleted).2]
    simp [tagVersion]
  · simp at deleted

theorem publish_read_round_trip (s : State) (repo : Repo) (tag : Tag) (expected : Option Nat)
    (fact : Fact) (required : List Member) (next : State)
    (accepted : publish s .allowed repo tag expected fact required = (201, next)) :
    readObject next .allowed ⟨repo, fact.key, true⟩ false none =
      ⟨200, fact.bytes, some fact.key⟩ := by
  have verified := (accepted_tag_binds_verified_member s repo tag expected fact required next accepted).1
  unfold publish at accepted
  simp only [rejection] at accepted
  split at accepted
  · simp at accepted
  · split at accepted
    · simp at accepted
    · rw [← (Prod.mk.inj accepted).2]
      simp [readObject, rejection, verified]

theorem delete_preserves_shared_facts (s : State) (grant : Grant) (member : Member) :
    (erase s grant member).2.facts = s.facts := by
  cases grant <;> simp [erase, rejection]
  split <;> rfl

theorem delete_preserves_other_members (s : State) (grant : Grant)
    (member other : Member) (different : other ≠ member) :
    other ∈ (erase s grant member).2.members ↔ other ∈ s.members := by
  cases grant <;> simp [erase, rejection]
  split <;> simp [different]

theorem referrer_is_scoped_to_member (s : State) (repo : Repo) (wanted digest : Digest)
    (artifact : Option Nat) (found : digest ∈ (referrers s .allowed repo (some wanted) artifact).2) :
    (⟨repo, digest, true⟩ : Member) ∈ s.members := by
  simp only [referrers, rejection, List.mem_map, List.mem_filter, decide_eq_true_eq] at found
  obtain ⟨item, ⟨_, constraints⟩, rfl⟩ := found
  exact constraints.2.2.2

theorem denied_discovery_hides_state (s t : State) (grant : Grant) (repo : Repo)
    (subject artifact : Option Nat) (denied : grant ≠ .allowed) :
    tags s grant repo = tags t grant repo ∧
    referrers s grant repo subject artifact = referrers t grant repo subject artifact := by
  cases grant <;> simp_all [tags, referrers, rejection]

end RegistryServe
