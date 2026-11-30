import ModelCheck

/-! Model the detached publication fence and the consumer's observations.
CIDs are abstract tokens. Rust supplies the digest, codec, index and byte
checks. The authority supplies an unchanged transactional observation. -/
namespace BoardContract

structure Head where
  commit : Option Nat
  generation : Nat
  deriving DecidableEq

structure Plan where
  base : Head
  next : Nat
  retained : List Nat

inductive Admission where
  | staleBase | staleGeneration | invalidPlan | missingDependency | installed
  deriving DecidableEq

/-- The authority supplies the base closure derived from its current head. -/
def admit (plan : Plan) (head : Head) (baseClosure : List Nat) (available : Nat → Bool) : Admission :=
  if head.commit ≠ plan.base.commit then .staleBase
  else if head.generation ≠ plan.base.generation then .staleGeneration
  else if ¬ (head.commit = none ↔ head.generation = 0) then .invalidPlan
  else if (baseClosure ++ plan.retained).all available then .installed
  else .missingDependency

def install (plan : Plan) (head : Head) (baseClosure : List Nat) (available : Nat → Bool) : Head :=
  if admit plan head baseClosure available = .installed then ⟨some plan.next, head.generation + 1⟩
  else head

theorem stale_base (h : head.commit ≠ plan.base.commit) :
    admit plan head baseClosure available = .staleBase ∧ install plan head baseClosure available = head := by
  simp [install, admit, h]

theorem stale_generation (same : head.commit = plan.base.commit)
    (h : head.generation ≠ plan.base.generation) :
    admit plan head baseClosure available = .staleGeneration ∧ install plan head baseClosure available = head := by
  simp [install, admit, same, h]

theorem invalid_genesis (h : generation ≠ 0) :
    admit plan ⟨none, generation⟩ baseClosure available ≠ .installed := by
  by_cases root : plan.base.commit = none
  · by_cases gen : generation = plan.base.generation
    · have nonzero : plan.base.generation ≠ 0 := gen ▸ h
      simp [admit, root, gen, nonzero]
    · simp [admit, root, gen]
  · have other : none ≠ plan.base.commit := Ne.symm root
    simp [admit, other]

theorem collected_dependency (genesis : plan.base.commit = none ↔ plan.base.generation = 0)
    (h : ∃ cid ∈ baseClosure ++ plan.retained, available cid = false) :
    admit plan plan.base baseClosure available = .missingDependency ∧
      install plan plan.base baseClosure available = plan.base := by
  obtain ⟨cid, mem, missing⟩ := h
  have unavailable : (baseClosure ++ plan.retained).all available = false := by
    cases eq : (baseClosure ++ plan.retained).all available
    · rfl
    · have present := List.all_eq_true.mp eq cid mem
      simp [missing] at present
  simp [install, admit, unavailable, genesis]

theorem base_dependency_cannot_be_substituted {plan : Plan}
    (genesis : plan.base.commit = none ↔ plan.base.generation = 0)
    (mem : cid ∈ baseClosure) (missing : available cid = false) :
    admit {plan with retained := []} plan.base baseClosure available = .missingDependency := by
  refine (collected_dependency (plan := {plan with retained := []}) genesis ?_).1
  exact ⟨cid, by simpa, missing⟩

theorem intact_install (genesis : plan.base.commit = none ↔ plan.base.generation = 0)
    (h : ∀ cid ∈ baseClosure ++ plan.retained, available cid = true) :
    install plan plan.base baseClosure available = ⟨some plan.next, plan.base.generation + 1⟩ := by
  simp [install, admit, List.all_eq_true.mpr h, genesis]

inductive Payload where
  | missing | corrupt | unsupported | malformed | null | valid

inductive Binding where
  | absent | mismatch | missing | corrupt | unsupported | malformed | null | verified
  deriving DecidableEq

def binding (expected : Nat) (actual : Option Nat) (read : Nat → Payload)
    (requiresProfile : Bool := false) : Binding :=
  match actual with
  | none => .absent
  | some cid =>
    if cid ≠ expected then .mismatch else
      match read cid with
      | .missing => .missing
      | .corrupt => .corrupt
      | .unsupported => .unsupported
      | .malformed => .malformed
      | .null => if requiresProfile then .malformed else .null
      | .valid => .verified

theorem binding_separates (cid other : Nat) (different : other ≠ cid) :
    ([binding cid none (fun _ => .null), binding cid (some cid) (fun _ => .null),
      binding cid (some cid) (fun _ => .missing), binding cid (some cid) (fun _ => .corrupt),
      binding cid (some cid) (fun _ => .unsupported), binding cid (some other) (fun _ => .null),
      binding cid (some cid) (fun _ => .malformed),
      binding cid (some cid) (fun _ => .valid)] : List Binding).Nodup := by
  simp [binding, different]

theorem required_profile_rejects_null (cid : Nat) :
    binding cid (some cid) (fun _ => .null) true = .malformed := by
  simp [binding]

structure Bound where
  root : Nat
  profile : Nat
  rule : Nat
  version : Nat
  context : Nat

inductive ClaimCheck where
  | rootMismatch | profileMismatch | ruleMismatch | versionMismatch | contextMismatch
  | rejected | verified
  deriving DecidableEq

def check (expected claim : Bound) (children evidence predicate : Bool) : ClaimCheck :=
  if claim.root ≠ expected.root then .rootMismatch
  else if claim.profile ≠ expected.profile then .profileMismatch
  else if claim.rule ≠ expected.rule then .ruleMismatch
  else if claim.version ≠ expected.version then .versionMismatch
  else if claim.context ≠ expected.context then .contextMismatch
  else if children && evidence && predicate then .verified
  else .rejected

theorem children_alone (expected : Bound) : check expected expected true true false = .rejected := by
  simp [check]

theorem exact_binding (ok : check expected claim children evidence predicate = .verified) :
    claim.root = expected.root ∧ claim.profile = expected.profile ∧ claim.rule = expected.rule ∧
      claim.version = expected.version ∧ claim.context = expected.context ∧
      children = true ∧ evidence = true ∧ predicate = true := by
  unfold check at ok
  split at ok <;> try contradiction
  split at ok <;> try contradiction
  split at ok <;> try contradiction
  split at ok <;> try contradiction
  split at ok <;> try contradiction
  split at ok <;> try contradiction
  simp_all

private def admissionName : Admission → String
  | .staleBase => "stale_base"
  | .staleGeneration => "stale_generation"
  | .invalidPlan => "invalid_plan"
  | .missingDependency => "missing_dependency"
  | .installed => "installed"

private def bindingName : Binding → String
  | .absent => "unbound"
  | .mismatch => "mismatch"
  | .missing => "missing"
  | .corrupt => "corrupt"
  | .unsupported => "unsupported"
  | .malformed => "malformed"
  | .null => "null"
  | .verified => "verified"

private def claimName : ClaimCheck → String
  | .rootMismatch => "root"
  | .profileMismatch => "profile"
  | .ruleMismatch => "rule"
  | .versionMismatch => "version"
  | .contextMismatch => "context"
  | .rejected => "rejected"
  | .verified => "verified"

def document (_ : Nat) : ModelCheck.Json :=
  let plan : Plan := ⟨⟨some 1, 3⟩, 2, [10]⟩
  let invalid : Plan := ⟨⟨none, 1⟩, 2, []⟩
  let early : Plan := ⟨⟨some 1, 0⟩, 2, []⟩
  let bound : Bound := ⟨1, 2, 3, 4, 5⟩
  .obj [
    ("admission", .arr (([
      admit plan ⟨none, 3⟩ [10] (fun _ => true),
      admit plan ⟨some 1, 2⟩ [10] (fun _ => true),
      admit plan plan.base [10] (fun _ => false),
      admit plan plan.base [10] (fun _ => true),
      admit invalid invalid.base [] (fun _ => true),
      admit early early.base [10] (fun _ => true),
      admit {plan with retained := []} plan.base [10] (fun _ => false)
    ] : List Admission).map fun a => .str (admissionName a))),
    ("binding", .arr (([
      binding 7 none (fun _ => .valid),
      binding 7 (some 7) (fun _ => .null),
      binding 7 (some 7) (fun _ => .missing),
      binding 7 (some 7) (fun _ => .corrupt),
      binding 7 (some 7) (fun _ => .unsupported),
      binding 7 (some 8) (fun _ => .valid),
      binding 7 (some 7) (fun _ => .malformed),
      binding 7 (some 7) (fun _ => .valid),
      binding 7 (some 7) (fun _ => .null) true
    ] : List Binding).map fun a => .str (bindingName a))),
    ("claim", .arr (([
      check bound {bound with root := 0} true true true,
      check bound {bound with profile := 0} true true true,
      check bound {bound with rule := 0} true true true,
      check bound {bound with version := 0} true true true,
      check bound {bound with context := 0} true true true,
      check bound bound true true false,
      check bound bound true true true
    ] : List ClaimCheck).map fun a => .str (claimName a)))]

end BoardContract
