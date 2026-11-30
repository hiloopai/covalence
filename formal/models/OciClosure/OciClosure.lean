import Std

/-!
# Checked OCI closure traversal

Digest and media-type numbers stand for canonical identities. An observation
represents the identity computed from the bytes returned by the source.
The model separates edges from content identities and counts each visited
edge against fuel. It does not model HTTP, decompression, or projection.
-/

namespace OciClosure

inductive Kind where
  | index
  | manifest
  | blob
  deriving DecidableEq, Repr

structure Descriptor where
  digest : Nat
  size : Nat := 1
  media : Kind
  deriving DecidableEq, Repr

structure Platform where
  os : Nat
  arch : Nat
  variant : Option Nat := none
  deriving DecidableEq, Repr

def Platform.normal (p : Platform) : Platform :=
  if (p.arch = 1 ∧ p.variant = some 1) ∨ (p.arch = 2 ∧ p.variant = some 8)
  then { p with variant := none } else p

structure Edge where
  descriptor : Descriptor
  platform : Option Platform := none
  attestation : Bool := false
  deriving DecidableEq, Repr

inductive Mode where
  | selected
  | all
  | artifact
  deriving DecidableEq, Repr

structure Entry where
  observed : Descriptor
  children : List Edge := []
  isOpaque : Bool := false
  subject : Option Nat := none
  deriving Repr

abbrev Supply := List (Nat × Entry)

inductive Failure where
  | missing
  | digest
  | size
  | media
  | subject
  | ambiguous
  | platform
  | budget
  deriving DecidableEq, Repr

structure Checked where
  requested : Descriptor
  observed : Descriptor
  identity : requested = observed

def check (requested observed : Descriptor) : Except Failure Checked :=
  if h : requested = observed then .ok ⟨requested, observed, h⟩
  else if requested.digest ≠ observed.digest then .error .digest
  else if requested.size ≠ observed.size then .error .size
  else .error .media

def select (first : Option Descriptor) (next : Descriptor) : Except Failure (Option Descriptor) :=
  match first with
  | none => .ok (some next)
  | some prior =>
    if prior = next then .ok (some prior) else .error .ambiguous

def candidate (platform : Platform) (parent : Bool) (edge : Edge) : Bool :=
  parent && !edge.attestation &&
    match edge.platform with
    | some declared => decide (platform.normal = declared.normal)
    | none => decide (edge.descriptor.media = .index)

inductive Action where
  | skip
  | visit (candidate required : Bool)
  deriving DecidableEq, Repr

def indexAction (mode : Mode) (platform : Platform) (parent : Bool) (edge : Edge) : Action :=
  let chosen := candidate platform parent edge
  let unqualifiedIndex := decide (edge.descriptor.media = .index ∧ edge.platform = none)
  if mode = .selected ∧ !chosen then .skip
  else .visit chosen (chosen && (decide (mode = .selected) || !unqualifiedIndex))

structure Work where
  descriptor : Descriptor
  candidate : Bool := false
  required : Bool := false

inductive Task where
  | visit (work : Work)
  | keep (descriptor : Descriptor)

structure Evidence where
  selected : Option Descriptor := none
  checked : List Checked := []
  referenced : List Descriptor := []

private def tasks (mode : Mode) (platform : Platform) (work : Work) (entry : Entry) :
    List Task :=
  if work.descriptor.media = .index then
    entry.children.map fun edge =>
      match indexAction mode platform (work.candidate && !entry.isOpaque) edge with
      | .skip => .keep edge.descriptor
      | .visit selected required => .visit ⟨edge.descriptor, selected, required⟩
  else if work.descriptor.media = .manifest && (!entry.isOpaque || decide (mode ≠ .selected)) then
    entry.children.map fun edge => .visit ⟨edge.descriptor, false, work.candidate && !entry.isOpaque⟩
  else []

def walk (mode : Mode) (platform : Platform) (supply : Supply) :
    Nat → List Task → Evidence → Except Failure Evidence
  | _, [], state => .ok state
  | 0, _ :: _, _ => .error .budget
  | fuel + 1, .keep d :: tail, state =>
    walk mode platform supply fuel tail { state with referenced := d :: state.referenced }
  | fuel + 1, .visit work :: tail, state =>
    match supply.lookup work.descriptor.digest with
    | none =>
      if work.required then .error .missing
      else walk mode platform supply fuel tail
        { state with referenced := work.descriptor :: state.referenced }
    | some entry => do
      let checked ← check work.descriptor entry.observed
      let chosen ←
        if work.candidate && !entry.isOpaque && decide (work.descriptor.media = .manifest)
        then select state.selected work.descriptor else .ok state.selected
      walk mode platform supply fuel (tasks mode platform work entry ++ tail)
        { state with selected := chosen, checked := checked :: state.checked }

def run (mode : Mode) (platform : Platform) (supply : Supply) (root : Descriptor)
    (subject : Option Nat) (fuel : Nat) : Except Failure Evidence := do
  if mode = .artifact then
    let some entry := supply.lookup root.digest | .error .missing
    let _ ← check root entry.observed
    if subject.isNone || entry.subject != subject then
      throw .subject
  let state ← walk mode platform supply fuel
    [.visit ⟨root, decide (mode ≠ .artifact), true⟩] {}
  if mode ≠ .artifact ∧ state.selected.isNone then throw .platform
  return state

def canPublishWhole (mode : Mode) (root : Descriptor) (state : Evidence) : Bool :=
  state.referenced.isEmpty && decide (mode ≠ .selected ∨ root.media ≠ .index)

theorem checked_descriptor_sound (requested observed : Descriptor) (result : Checked)
    (accepted : check requested observed = .ok result) : requested = observed := by
  unfold check at accepted
  split at accepted
  · assumption
  · split at accepted
    · contradiction
    · split at accepted <;> contradiction

theorem corrupt_digest_refused (requested observed : Descriptor)
    (corrupt : requested.digest ≠ observed.digest) :
    check requested observed = .error .digest := by
  have different : requested ≠ observed := fun h => corrupt (congrArg Descriptor.digest h)
  simp [check, different, corrupt]

theorem aliases_preserve_first (prior next : Descriptor) (same : prior = next) :
    select (some prior) next = .ok (some prior) := by simp [select, same]

theorem distinct_matches_refused (prior next : Descriptor) (different : prior ≠ next) :
    select (some prior) next = .error .ambiguous := by simp [select, different]

theorem selected_skips_unmatched (platform : Platform) (parent : Bool) (edge : Edge)
    (other : candidate platform parent edge = false) :
    indexAction .selected platform parent edge = .skip := by
  simp [indexAction, other]

theorem all_visits_alternate_edge (platform : Platform) (parent : Bool) (edge : Edge)
    (other : candidate platform parent edge = false) :
    indexAction .all platform parent edge = .visit false false := by
  simp [indexAction, other]

theorem absent_optional_keeps_edge (mode : Mode) (platform : Platform) (supply : Supply)
    (d : Descriptor) (state : Evidence) (absent : supply.lookup d.digest = none) :
    walk mode platform supply 1 [.visit ⟨d, false, false⟩] state =
      .ok { state with referenced := d :: state.referenced } := by simp [walk, absent]

theorem absent_required_aborts (mode : Mode) (platform : Platform) (supply : Supply)
    (d : Descriptor) (state : Evidence) (absent : supply.lookup d.digest = none) :
    walk mode platform supply 1 [.visit ⟨d, true, true⟩] state = .error .missing := by
  simp [walk, absent]

theorem artifact_rejects_wrong_subject (platform : Platform) (supply : Supply) (root : Descriptor)
    (entry : Entry) (subject : Nat) (fuel : Nat) (found : supply.lookup root.digest = some entry)
    (identity : root = entry.observed) (wrong : entry.subject ≠ some subject) :
    run .artifact platform supply root (some subject) fuel = .error .subject := by
  subst root
  simp [run, found, wrong, check] <;> rfl

theorem artifact_without_children_does_not_fetch_subject (platform : Platform) (root : Descriptor)
    (subject : Nat) :
    ∃ evidence, run .artifact platform [(root.digest, ⟨root, [], true, some subject⟩)]
      root (some subject) 1 = .ok evidence ∧ evidence.selected = none ∧
      evidence.checked.map (·.requested) = [root] ∧ evidence.referenced = [] := by
  refine ⟨{ checked := [⟨root, root, rfl⟩] }, ?_⟩
  simp [run, walk, check, tasks] <;> rfl

theorem corrupt_optional_aborts (mode : Mode) (platform : Platform) (supply : Supply)
    (d : Descriptor) (entry : Entry) (state : Evidence)
    (found : supply.lookup d.digest = some entry) (bad : d.digest ≠ entry.observed.digest) :
    walk mode platform supply 1 [.visit ⟨d, false, false⟩] state = .error .digest := by
  simp [walk, found, corrupt_digest_refused d entry.observed bad] <;> rfl

theorem incomplete_cannot_publish_whole (mode : Mode) (root : Descriptor) (evidence : Evidence)
    (d : Descriptor) (ds : List Descriptor) (missing : evidence.referenced = d :: ds) :
    canPublishWhole mode root evidence = false := by simp [canPublishWhole, missing]

theorem whole_publication_requires_complete_closure (mode : Mode) (root : Descriptor)
    (evidence : Evidence) (allowed : canPublishWhole mode root evidence = true) :
    evidence.referenced = [] ∧ (mode ≠ .selected ∨ root.media ≠ .index) := by
  simpa [canPublishWhole] using allowed

theorem selected_index_cannot_publish_whole (root : Descriptor) (evidence : Evidence)
    (index : root.media = .index) : canPublishWhole .selected root evidence = false := by
  simp [canPublishWhole, index]

end OciClosure
