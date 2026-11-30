import ModelCheck

/-!
# Prover arena

A job checks one proof against a dataset commit that never changes. Its
*witness* is every block the verdict reads: the checker, the theory, its
syntax, its imports, the proof and the commit.

* Missing data is not a logical rejection: absent witness blocks give
  `missing`, listed in witness order, whatever the pins or the kernel say.
* `rejected` and `accepted` need a complete witness whose pinned CIDs agree
  with the commit. The outcome depends only on the witness blocks.
* Collection keeps the blocks that a live root reaches: the ref head, the open
  job arena or a retention claim. While the claim reaches the whole witness, a
  replay after the head moves and the arena closes gives the same outcome. If
  no root reaches a witness block, the replay is `missing`, never `rejected`.
* Promotion runs its checks in order and reports the first failure: the
  checker ref names exactly the presented head (`stale`, nothing read), every
  input is readable (`missing`), the certificate is bound to the exact head
  and candidate manifests (`unbound`), the edit changes only the theory
  (`unsupported`), the old kernel accepts every obligation (`rejected`), and
  the final compare-and-swap finds the ref unmoved (`moved`, nothing
  published). If each rule of the new theory is old or derivable, a sound
  theory stays sound.
* Only a certified promotion moves a checker ref: `publish` refuses it,
  `install` creates one only under an absent name, and no ref changes kind.
  Over any run a checker ref moves only along certified upgrades, so a sound
  checker theory stays sound.
* Collection is exclusive: it captures the roots only while no other handle
  is open, and no handle opens until it has swapped and reopened the store.
  So every open handle is on the current store, and every acknowledged claim
  keeps its blocks. Without the lock, a claim made after root capture, or
  through a handle that outlives the swap, is acknowledged but loses its
  blocks.

Abstracted: bytes and hashing (CIDs and object IDs are naturals; a store only
says whether a block is present), Prolly tree traversal (a root reaches a set
of roles), the Metamath kernel (a boolean verdict, a certification relation
between checkers, or derivability under an abstract substitution), and the
files, locks and SQLite of the authority: refs are a map from names that a
reopen keeps, a block store is an epoch with the claims whose blocks it holds,
each request is atomic, and the directory lock is only the precondition of
`begin` and the wait in `open`.
-/

namespace ProverArena

/-! ## Check outcomes -/

/-- The part a block plays in a check. -/
inductive Role where
  | checker | theory | «syntax» | «import» | proof | commit
  deriving DecidableEq

/-- The role's name in the vectors. -/
def Role.name : Role → String
  | .checker => "checker" | .theory => "theory" | .syntax => "syntax"
  | .import => "import" | .proof => "proof" | .commit => "commit"

/-- Every role a verdict reads, in reporting order. -/
def witness : List Role := [.checker, .theory, .syntax, .import, .proof, .commit]

/-- Which witness blocks a store holds. -/
abbrev Store := Role → Bool

/-- The result of one check. -/
inductive Outcome where
  | accepted | rejected | missing (roles : List Role) | mismatch
  deriving DecidableEq

/-- Missing blocks first, then the pins, then the kernel. `pins`: the pinned
CIDs agree with what the commit resolves. `kernel`: the kernel accepts the
complete inputs. -/
def check (store : Store) (pins kernel : Bool) : Outcome :=
  let miss := witness.filter (fun r => !store r)
  if miss ≠ [] then .missing miss
  else if !pins then .mismatch
  else if kernel then .accepted else .rejected

/-- No witness block is absent iff every witness role is present. -/
theorem absent_nil_iff {s : Store} :
    witness.filter (fun r => !s r) = [] ↔ ∀ r ∈ witness, s r = true := by
  simp [List.filter_eq_nil_iff]

/-- A missing report does not depend on the pins or the kernel. -/
theorem missing_independent_of_kernel {s : Store} {p k : Bool} {l : List Role}
    (h : check s p k = .missing l) (p' k' : Bool) : check s p' k' = .missing l := by
  by_cases hm : witness.filter (fun r => !s r) = []
  · cases p <;> cases k <;> simp [check, hm] at h
  · simpa [check, hm] using h

/-- A rejection means a complete witness, agreeing pins and a refusing kernel. -/
theorem rejected_complete {s : Store} {p k : Bool} (h : check s p k = .rejected) :
    (∀ r ∈ witness, s r = true) ∧ p = true ∧ k = false := by
  by_cases hm : witness.filter (fun r => !s r) = []
  · cases p <;> cases k <;> simp_all [check, absent_nil_iff.mp hm]
  · simp [check, hm] at h

/-- Acceptance means a complete witness, agreeing pins and an accepting kernel. -/
theorem accepted_iff {s : Store} {p k : Bool} :
    check s p k = .accepted ↔ (∀ r ∈ witness, s r = true) ∧ p = true ∧ k = true := by
  rw [← absent_nil_iff]
  by_cases hm : witness.filter (fun r => !s r) = []
  · cases p <;> cases k <;> simp [check, hm]
  · simp [check, hm]

/-- A missing report is non-empty and lists only absent blocks. -/
theorem missing_lists_absent {s : Store} {p k : Bool} {l : List Role}
    (h : check s p k = .missing l) : l ≠ [] ∧ ∀ r ∈ l, s r = false := by
  by_cases hm : witness.filter (fun r => !s r) = []
  · cases p <;> cases k <;> simp [check, hm] at h
  · simp [check, hm] at h
    subst h
    exact ⟨hm, fun r hr => by simpa using (List.mem_filter.mp hr).2⟩

/-- The outcome depends only on the witness blocks. -/
theorem witness_replay {s t : Store} (agree : ∀ r ∈ witness, s r = t r) (p k : Bool) :
    check s p k = check t p k := by
  have same : witness.filter (fun r => !s r) = witness.filter (fun r => !t r) :=
    List.filter_congr fun r hr => by rw [agree r hr]
  simp only [check, same]

/-! ## Retention, head moves and arena close -/

/-- Collection keeps a block iff a live root (the ref head, the open job arena
or a retention claim) reaches it. Moving the head or closing the arena only
changes `live`. -/
def collect (live : Role → Bool) (s : Store) : Store := fun r => live r && s r

/-- While the retained verdict root reaches the whole witness, collection
keeps the outcome, wherever the head is and whether the arena is open. -/
theorem retained_replay {live : Role → Bool} (covers : ∀ r ∈ witness, live r = true)
    (s : Store) (p k : Bool) : check (collect live s) p k = check s p k :=
  witness_replay (fun r hr => by simp [collect, covers r hr]) p k

/-- A witness block that no live root reaches is reported missing, whatever
the pins and the kernel say. -/
theorem unretained_reports_missing {live : Role → Bool} {r : Role} (hr : r ∈ witness)
    (dead : live r = false) (s : Store) (p k : Bool) :
    ∃ l, check (collect live s) p k = .missing l ∧ r ∈ l := by
  have gone : r ∈ witness.filter (fun x => !collect live s x) := by
    simp [collect, dead, hr]
  exact ⟨_, ite_eq_left (List.ne_nil_of_mem gone), gone⟩

/-- Live after the head moved to a new commit and the job arena closed. The
new head still reaches the shared checker, theory, syntax and imports, but not
the old proof or commit; a retention claim on the verdict root reaches all. -/
def liveAfter (retained : Bool) : Role → Bool
  | .proof | .commit => retained
  | _ => true

/-! ## Checker-edit promotion

As in the SelfEdit contract, a certificate proves `upgrade before after` for
two complete manifests, `upgrade` is injective, and the old kernel checks the
certificate before the candidate becomes active.

Promotion runs its checks in this order and reports the first failure:

1. the checker ref names exactly the presented head, target and generation
   (`stale`; nothing is read);
2. every input is readable (`missing`);
3. the certificate is bound to `upgrade head candidate` (`unbound`);
4. the edit changes only the theory (`unsupported`);
5. the old kernel accepts every obligation (`rejected`);
6. the final compare-and-swap finds the ref still at the head (`moved`: the
   candidate is certified, but another promotion landed during certification
   and nothing is published). -/

/-- Identities of the artifacts of one checker epoch. -/
structure Manifest where
  (code abi theory semantics schema state : Nat)
  deriving DecidableEq

/-- The statement an upgrade certificate proves. -/
abbrev Claim := Manifest × Manifest

/-- The upgrade statement for two complete manifests. -/
def upgrade (before after : Manifest) : Claim := (before, after)

/-- Equal upgrade statements name the same manifests. -/
theorem upgrade_binds {a b a' b' : Manifest} (h : upgrade a b = upgrade a' b') :
    a = a' ∧ b = b' := Prod.mk.inj h

/-- How a certificate's recorded claim relates to `upgrade current candidate`. -/
inductive Binding where
  | exact | otherCandidate | otherBase
  deriving DecidableEq

/-- Compare the recorded claim with the requested upgrade, candidate first. -/
def Binding.of (current candidate : Manifest) (recorded : Claim) : Binding :=
  if recorded.2 ≠ candidate then .otherCandidate
  else if recorded.1 ≠ current then .otherBase
  else .exact

/-- A binding is exact iff the recorded claim is the requested upgrade. -/
theorem Binding.exact_iff {current candidate : Manifest} {recorded : Claim} :
    Binding.of current candidate recorded = .exact ↔ recorded = upgrade current candidate := by
  obtain ⟨before, after⟩ := recorded
  by_cases ha : after = candidate <;> by_cases hb : before = current <;>
    simp [Binding.of, upgrade, ha, hb]

/-- A certificate recorded for any other pair of manifests is not bound. -/
theorem unrelated_not_exact {current candidate a b : Manifest}
    (h : (a, b) ≠ (current, candidate)) : Binding.of current candidate (upgrade a b) ≠ .exact :=
  fun bound => by
    obtain ⟨rfl, rfl⟩ := upgrade_binds (Binding.exact_iff.mp bound)
    exact h rfl

/-- Whether the candidate changes only the theory, or also the code, ABI,
semantics, schema or syntax. -/
inductive Edit where
  | theory | code
  deriving DecidableEq

/-- The result of a promotion attempt. -/
inductive Promotion where
  /-- The ref now names the candidate. -/
  | promoted
  /-- Some input is unreadable; nothing was judged. -/
  | missing
  /-- The certificate is for another upgrade. -/
  | unbound
  /-- The edit changes more than the theory. -/
  | unsupported
  /-- The old kernel refused the certificate. -/
  | rejected
  /-- The ref does not name the presented head; nothing was read. -/
  | stale
  /-- Certified, but the ref moved before the final compare-and-swap; nothing
  was published. -/
  | moved
  deriving DecidableEq

/-- Decide a promotion; the first failing check wins.

* `observed`: the checker ref names exactly the presented head, else `stale`.
* `present`: the candidate manifest, the certificate and its proof text are
  readable, else `missing`.
* `binding`: the certificate's claim is the requested upgrade, else `unbound`.
* `edit`: the candidate changes only the theory, else `unsupported`.
* `proofValid`: the old kernel accepts every obligation, else `rejected`.
* `unmoved`: the final compare-and-swap finds the ref still at the head, else
  `moved`. -/
def promote (observed present : Bool) (binding : Binding) (edit : Edit)
    (proofValid unmoved : Bool) : Promotion :=
  if !observed then .stale
  else if !present then .missing
  else if binding ≠ .exact then .unbound
  else if edit = .code then .unsupported
  else if !proofValid then .rejected
  else if !unmoved then .moved
  else .promoted

/-- Promotion needs every check to pass. -/
theorem promoted_iff {observed present binding edit proofValid unmoved} :
    promote observed present binding edit proofValid unmoved = .promoted ↔
      observed = true ∧ present = true ∧ binding = .exact ∧ edit = .theory ∧
        proofValid = true ∧ unmoved = true := by
  cases observed <;> cases present <;> cases binding <;> cases edit <;> cases proofValid <;>
    cases unmoved <;> simp [promote]

/-- A head the ref does not name is `stale`, whatever the other checks say. -/
theorem stale_first {observed present binding edit proofValid unmoved} (h : observed = false) :
    promote observed present binding edit proofValid unmoved = .stale := by
  simp [promote, h]

/-- An unbound certificate never promotes; with the head observed and readable
inputs it is `unbound`, before the kernel is consulted. -/
theorem unrelated_refused {observed present binding edit proofValid unmoved}
    (h : binding ≠ .exact) :
    promote observed present binding edit proofValid unmoved ≠ .promoted ∧
      (observed = true → present = true →
        promote observed present binding edit proofValid unmoved = .unbound) := by
  cases observed <;> cases present <;> simp [promote, h]

/-- A proof the old kernel refuses never promotes. -/
theorem invalid_proof_refused {observed present binding edit proofValid unmoved}
    (h : proofValid = false) :
    promote observed present binding edit proofValid unmoved ≠ .promoted := by
  simp [promoted_iff, h]

/-- `moved` means every other check passed and only the final compare-and-swap
failed. -/
theorem moved_iff {observed present binding edit proofValid unmoved} :
    promote observed present binding edit proofValid unmoved = .moved ↔
      observed = true ∧ present = true ∧ binding = .exact ∧ edit = .theory ∧
        proofValid = true ∧ unmoved = false := by
  cases observed <;> cases present <;> cases binding <;> cases edit <;> cases proofValid <;>
    cases unmoved <;> simp [promote]

/-! ## Conservative theory edits -/

/-- An inference rule: from instances of `hyps`, infer that instance of `concl`. -/
structure Rule (Stmt : Type) where
  hyps : List Stmt
  concl : Stmt

section Derivability

variable {Stmt Subst : Type}

/-- Statements derivable with the rules of `T`; `apply σ` instantiates one. -/
inductive Provable (apply : Subst → Stmt → Stmt) (T : Rule Stmt → Prop) : Stmt → Prop
  | use (r : Rule Stmt) (hr : T r) (σ : Subst)
      (hyps : ∀ x ∈ r.hyps, Provable apply T (apply σ x)) : Provable apply T (apply σ r.concl)

/-- Every instance of `r` is provable in `T` once its hypotheses are. -/
def DerivableRule (apply : Subst → Stmt → Stmt) (T : Rule Stmt → Prop) (r : Rule Stmt) : Prop :=
  ∀ σ, (∀ x ∈ r.hyps, Provable apply T (apply σ x)) → Provable apply T (apply σ r.concl)

/-- Everything provable in `T` is valid. -/
def Sound (apply : Subst → Stmt → Stmt) (T : Rule Stmt → Prop) (Valid : Stmt → Prop) : Prop :=
  ∀ s, Provable apply T s → Valid s

/-- Old or derivable rules prove nothing new. -/
theorem conservative {apply : Subst → Stmt → Stmt} {T T' : Rule Stmt → Prop}
    (covered : ∀ r, T' r → T r ∨ DerivableRule apply T r) {s : Stmt}
    (h : Provable apply T' s) : Provable apply T s := by
  induction h with
  | use r hr σ _ ih =>
    rcases covered r hr with old | derived
    · exact .use r old σ ih
    · exact derived σ ih

/-- A theory whose rules are all old or derivable keeps a sound checker sound. -/
theorem promotion_preserves_soundness {apply : Subst → Stmt → Stmt} {T T' : Rule Stmt → Prop}
    {Valid : Stmt → Prop} (sound : Sound apply T Valid)
    (covered : ∀ r, T' r → T r ∨ DerivableRule apply T r) : Sound apply T' Valid :=
  fun s h => sound s (conservative covered h)

/-- A promoted candidate is sound if the current theory is, and the old kernel
accepts the obligations of a claim `(before, after)` only when each rule of
the `after` theory is a `before` rule or derivable from them. -/
theorem promoted_sound {apply : Subst → Stmt → Stmt} {Valid : Stmt → Prop}
    {theoryOf : Manifest → Rule Stmt → Prop} {current candidate : Manifest} {recorded : Claim}
    {observed present edit proofValid unmoved}
    (kernel : proofValid = true → ∀ r, theoryOf recorded.2 r →
      theoryOf recorded.1 r ∨ DerivableRule apply (theoryOf recorded.1) r)
    (h : promote observed present (.of current candidate recorded) edit proofValid unmoved =
      .promoted)
    (sound : Sound apply (theoryOf current) Valid) : Sound apply (theoryOf candidate) Valid := by
  obtain ⟨-, -, bound, -, valid, -⟩ := promoted_iff.mp h
  obtain rfl := Binding.exact_iff.mp bound
  exact promotion_preserves_soundness sound (kernel valid)

end Derivability

/-! ## Checker ref single writer

The authority keeps named refs. Each is a data ref or a checker ref, with a
target and a generation. Requests:

* `publish` moves a data ref by compare-and-swap on its generation (0 for an
  absent name); on a checker ref it answers `protected` and changes nothing.
* `install` creates a checker ref at generation 1, only under an absent name.
* `promote` moves a checker ref only from exactly the presented head, and only
  to a candidate that the old kernel certifies from the head's target.
* `reopen` changes nothing: refs persist.

Names and targets are naturals. `certified a b` stands for the old kernel's
verdict on the upgrade from checker `a` to checker `b`. -/

/-- Zero or more `r` steps lead from `a` to the end point. Core Lean has no
`Relation.ReflTransGen`; this has the same constructors. -/
inductive ReflTransGen {α : Type} (r : α → α → Prop) (a : α) : α → Prop
  /-- No step. -/
  | refl : ReflTransGen r a a
  /-- One more step. -/
  | tail {b c : α} : ReflTransGen r a b → r b c → ReflTransGen r a c

namespace Refs

/-- Whether a ref is a data ref or a checker ref. -/
inductive Kind where
  | data | checker
  deriving DecidableEq

/-- A ref's kind, target and generation. -/
structure Ref where
  kind : Kind
  target : Nat
  generation : Nat
  deriving DecidableEq

/-- A checker ref's target and generation, as a caller observed them. -/
structure Head where
  target : Nat
  generation : Nat
  deriving DecidableEq

/-- The refs by name; `none` for an absent name. -/
abbrev State := Nat → Option Ref

/-- No refs. -/
def empty : State := fun _ => none

/-- Replace the ref called `name`. -/
def put (s : State) (name : Nat) (r : Ref) : State :=
  fun n => if n = name then some r else s n

/-- A request to the authority. -/
inductive Op where
  /-- Point a data ref at `target` if its generation is `expected` (0 when absent). -/
  | publish (name expected target : Nat)
  /-- Create a checker ref at `target`. -/
  | install (name target : Nat)
  /-- Move a checker ref from exactly `head` to `candidate`. -/
  | promote (name : Nat) (head : Head) (candidate : Nat)
  /-- Close and reopen the authority. -/
  | reopen

/-- The authority's answer to a request. -/
inductive Answer where
  /-- Done; the ref's new generation. -/
  | ok (generation : Nat)
  /-- Refused: the ref is not what the request expects. Carries the ref's
  generation; for `promote`, the checker ref's generation, 0 if there is none. -/
  | stale (generation : Nat)
  /-- `publish` refused a checker ref. -/
  | «protected»
  /-- The checker ref names the candidate; its new generation. -/
  | promoted (generation : Nat)
  /-- The old kernel does not certify the upgrade; nothing changed. -/
  | refused
  /-- The authority was closed and reopened. -/
  | reopened
  deriving DecidableEq

/-- The generation of a ref, 0 when absent. -/
def generationOf : Option Ref → Nat
  | some r => r.generation
  | none => 0

/-- The generation of a checker ref, 0 when absent or a data ref. -/
def checkerGeneration : Option Ref → Nat
  | some ⟨.checker, _, g⟩ => g
  | _ => 0

/-- Whether a ref exists and is a checker ref. -/
def isChecker : Option Ref → Bool
  | some ⟨.checker, _, _⟩ => true
  | _ => false

/-- One request. `certified a b`: the old kernel certifies the upgrade from
checker `a` to checker `b`. -/
def step (certified : Nat → Nat → Bool) (s : State) : Op → State × Answer
  | .publish name expected target =>
    if isChecker (s name) then (s, .protected)
    else if generationOf (s name) = expected then
      (put s name ⟨.data, target, expected + 1⟩, .ok (expected + 1))
    else (s, .stale (generationOf (s name)))
  | .install name target =>
    match s name with
    | some r => (s, .stale r.generation)
    | none => (put s name ⟨.checker, target, 1⟩, .ok 1)
  | .promote name head candidate =>
    if s name = some ⟨.checker, head.target, head.generation⟩ then
      if certified head.target candidate then
        (put s name ⟨.checker, candidate, head.generation + 1⟩, .promoted (head.generation + 1))
      else (s, .refused)
    else (s, .stale (checkerGeneration (s name)))
  | .reopen => (s, .reopened)

/-- Run requests in order: the final refs and every answer. -/
def run (certified : Nat → Nat → Bool) (s : State) : List Op → State × List Answer
  | [] => (s, [])
  | op :: ops =>
    let next := step certified s op
    let rest := run certified next.1 ops
    (rest.1, next.2 :: rest.2)

/-- `publish` never moves a checker ref: it changes nothing and answers `protected`. -/
theorem publish_never_moves_checker {certified : Nat → Nat → Bool} {s : State}
    {name expected target t g : Nat} (h : s name = some ⟨.checker, t, g⟩) :
    step certified s (.publish name expected target) = (s, .protected) := by
  simp [step, isChecker, h]

/-- `install` creates a checker ref only under an absent name. Over an existing
ref of either kind it changes nothing and answers `stale` with that ref's
generation. -/
theorem install_needs_absent {certified : Nat → Nat → Bool} {s : State} {name target : Nat} :
    (s name = none →
        step certified s (.install name target) = (put s name ⟨.checker, target, 1⟩, .ok 1)) ∧
      ∀ r, s name = some r →
        step certified s (.install name target) = (s, .stale r.generation) := by
  constructor
  · intro h
    simp [step, h]
  · intro r h
    simp [step, h]

/-- If one step moves a checker ref, the step promoted that ref from exactly
its head to a candidate the old kernel certifies, and the ref now names the
candidate at the next generation. -/
theorem checker_moves_only_by_certified_promotion {certified : Nat → Nat → Bool} {s : State}
    {op : Op} {name target generation : Nat} (h : s name = some ⟨.checker, target, generation⟩)
    (moved : (step certified s op).1 name ≠ s name) :
    ∃ candidate, op = .promote name ⟨target, generation⟩ candidate ∧
      certified target candidate = true ∧
      (step certified s op).1 name = some ⟨.checker, candidate, generation + 1⟩ := by
  cases op with
  | publish n e t =>
    exfalso; apply moved
    by_cases hn : name = n
    · subst hn
      simp [step, isChecker, h]
    · simp only [step]
      split
      · rfl
      · split
        · simp [put, hn]
        · rfl
  | install n t =>
    exfalso; apply moved
    by_cases hn : name = n
    · subst hn
      simp [step, h]
    · simp only [step]
      split
      · rfl
      · simp [put, hn]
  | promote n hd c =>
    by_cases hn : name = n
    · subst hn
      by_cases at_head : s name = some ⟨.checker, hd.target, hd.generation⟩
      · have same : hd = ⟨target, generation⟩ := by
          rw [h] at at_head
          cases hd
          simp only [Option.some.injEq, Ref.mk.injEq, true_and] at at_head
          obtain ⟨rfl, rfl⟩ := at_head
          rfl
        subst same
        by_cases cert : certified target c = true
        · exact ⟨c, rfl, cert, by simp [step, h, cert, put]⟩
        · exfalso; apply moved
          simp [step, h, cert]
      · exfalso; apply moved
        simp [step, at_head]
    · exfalso; apply moved
      simp only [step]
      split
      · split
        · simp [put, hn]
        · rfl
      · rfl
  | reopen => exact absurd rfl moved

/-- Refs keep their kind: a checker ref stays a checker ref, and a data ref
never becomes one. -/
theorem kind_stable {certified : Nat → Nat → Bool} {s : State} {op : Op} {name : Nat} {r : Ref}
    (h : s name = some r) : ∃ r', (step certified s op).1 name = some r' ∧ r'.kind = r.kind := by
  cases op with
  | publish n e t =>
    by_cases hn : name = n
    · subst hn
      obtain ⟨k, t', g⟩ := r
      cases k
      · by_cases hg : g = e
        · exact ⟨⟨.data, t, e + 1⟩, by simp [step, h, isChecker, generationOf, hg, put], rfl⟩
        · exact ⟨⟨.data, t', g⟩, by simp [step, h, isChecker, generationOf, hg], rfl⟩
      · exact ⟨⟨.checker, t', g⟩, by simp [step, h, isChecker], rfl⟩
    · refine ⟨r, ?_, rfl⟩
      simp only [step]
      split
      · exact h
      · split
        · simp [put, hn, h]
        · exact h
  | install n t =>
    refine ⟨r, ?_, rfl⟩
    by_cases hn : name = n
    · subst hn
      simp [step, h]
    · simp only [step]
      split
      · exact h
      · simp [put, hn, h]
  | promote n hd c =>
    by_cases hn : name = n
    · subst hn
      by_cases at_head : s name = some ⟨.checker, hd.target, hd.generation⟩
      · rw [h] at at_head
        cases at_head
        by_cases cert : certified hd.target c = true
        · exact ⟨⟨.checker, c, hd.generation + 1⟩, by simp [step, h, cert, put], rfl⟩
        · exact ⟨⟨.checker, hd.target, hd.generation⟩, by simp [step, h, cert], rfl⟩
      · refine ⟨r, ?_, rfl⟩
        simp only [step]
        rw [ite_eq_right at_head]
        exact h
    · refine ⟨r, ?_, rfl⟩
      simp only [step]
      split
      · split
        · simp [put, hn, h]
        · exact h
      · exact h
  | reopen => exact ⟨r, h, rfl⟩

/-- After one step a checker ref is still a checker ref, at the same target
or at a target the old kernel certifies from it. -/
theorem step_checker {certified : Nat → Nat → Bool} {s : State} {op : Op} {name b g : Nat}
    (h : s name = some ⟨.checker, b, g⟩) :
    ∃ c g', (step certified s op).1 name = some ⟨.checker, c, g'⟩ ∧
      (c = b ∨ certified b c = true) := by
  by_cases moved : (step certified s op).1 name = s name
  · exact ⟨b, g, moved.trans h, .inl rfl⟩
  · obtain ⟨c, -, cert, h'⟩ := checker_moves_only_by_certified_promotion h moved
    exact ⟨c, g + 1, h', .inr cert⟩

/-- Any run moves a checker ref only along certified upgrades: it ends as a
checker ref whose target the start reaches by zero or more of them. -/
theorem checker_trace_certified {certified : Nat → Nat → Bool} (ops : List Op) {s : State}
    {name a g : Nat} (h : s name = some ⟨.checker, a, g⟩) :
    ∃ b g', (run certified s ops).1 name = some ⟨.checker, b, g'⟩ ∧
      ReflTransGen (fun x y => certified x y = true) a b := by
  suffices ∀ (ops : List Op) (s : State) (b g : Nat), s name = some ⟨.checker, b, g⟩ →
      ReflTransGen (fun x y => certified x y = true) a b →
      ∃ c g', (run certified s ops).1 name = some ⟨.checker, c, g'⟩ ∧
        ReflTransGen (fun x y => certified x y = true) a c from
    this ops s a g h .refl
  intro ops
  induction ops with
  | nil => exact fun s b g h chain => ⟨b, g, h, chain⟩
  | cons op ops ih =>
    intro s b g h chain
    obtain ⟨c, g', h', moved⟩ := step_checker (certified := certified) (op := op) h
    refine ih _ c g' h' ?_
    rcases moved with rfl | cert
    · exact chain
    · exact chain.tail cert

/-- A sound checker theory stays sound over any run, if the old kernel
certifies only upgrades whose new rules are old or derivable. -/
theorem checker_trace_sound {Stmt Subst : Type} {apply : Subst → Stmt → Stmt}
    {Valid : Stmt → Prop} {theoryOf : Nat → Rule Stmt → Prop} {certified : Nat → Nat → Bool}
    (kernel : ∀ a b, certified a b = true →
      ∀ r, theoryOf b r → theoryOf a r ∨ DerivableRule apply (theoryOf a) r)
    (ops : List Op) {s : State} {name a g : Nat} (h : s name = some ⟨.checker, a, g⟩)
    (sound : Sound apply (theoryOf a) Valid) :
    ∃ b g', (run certified s ops).1 name = some ⟨.checker, b, g'⟩ ∧
      Sound apply (theoryOf b) Valid := by
  obtain ⟨b, g', h', chain⟩ := checker_trace_certified ops h
  refine ⟨b, g', h', ?_⟩
  clear h'
  induction chain with
  | refl => exact sound
  | tail _ cert ih => exact promotion_preserves_soundness ih (kernel _ _ cert)

end Refs

/-! ## Collection exclusivity

Every live block-store handle (an open authority, or a store handle cloned
from it) holds the directory lock shared. `collect` closes its own handle,
takes the lock exclusively and holds it from staging cleanup through root
capture, copy, swap and reopen. In the model the lock is two rules: `begin`
captures the roots only while no other handle is open, and `open` answers
`blocked` (it waits) while a collection runs. The collector's handle stays
listed during the collection, and `finish` reopens it on the new store.

A store is an epoch. A handle opened on an older epoch writes into a file
that is gone: a claim through it is acknowledged, but its blocks are lost.

The mutant is the old code, which counted only the clones of one handle:
`begin` ignores other handles and `open` never waits.

The rename of the new store is the commit point. `collectFault` fails a
collection on one side of it: a check before the swap refuses it
(`displaced`), and a failure after it (the directory sync or the reopen)
leaves it `committed`, with the collector's handle failed, which the model
treats as closed. A refusal under the exclusive lock has closed the handle's
store, so it reopens it; if that fails too, the answer is `failed`: the store
is unchanged and the handle is failed. Every refusal leaves the state
unchanged (`refusal_unchanged`), `failed` leaves the store unchanged
(`failed_keeps_store`), and `committed` always swapped (`committed_swapped`). -/

namespace Collection

/-- Where a collection fails. -/
inductive Fault where
  /-- A check before the swap fails: the collection is refused. -/
  | beforeSwap
  /-- A step after the swap fails: the directory sync or the reopen. -/
  | afterSwap
  /-- The collection is refused under the lock, then the reopen fails. -/
  | refusedReopen

/-- A request on the authority's directory. -/
inductive Op where
  /-- Open a handle on the current store. -/
  | «open» (handle : Nat)
  /-- Close a handle. -/
  | close (handle : Nat)
  /-- Acknowledge a retention claim through a handle. -/
  | retain (handle claim : Nat)
  /-- Start collecting through a handle: capture the acknowledged claims as roots. -/
  | begin (handle : Nat)
  /-- Finish the collection: copy the roots' blocks, swap stores and reopen. -/
  | finish (handle : Nat)
  /-- `begin`, then `finish` if it succeeded. -/
  | collect (handle : Nat)
  /-- `collect`, failing at `fault`. -/
  | collectFault (handle : Nat) (fault : Fault)

/-- The answer to a request. -/
inductive Answer where
  /-- Done. -/
  | ok
  /-- Refused: the handle is collecting, a collection runs, or, with the
  lock, another handle is open. -/
  | busy
  /-- The handle is closed. -/
  | closed
  /-- No collection runs through this handle. -/
  | idle
  /-- The open waits: a collection holds the lock exclusively. -/
  | blocked
  /-- Refused before the swap: the path no longer reaches the store. -/
  | displaced
  /-- The swap committed, then a later step failed; the handle is failed. -/
  | committed
  /-- Nothing committed, but the handle could not reopen its store: it is failed. -/
  | failed
  deriving DecidableEq

/-- Whether an answer refuses the request: every answer except `ok`,
`committed` and `failed`. -/
def Answer.refuses : Answer → Bool
  | .ok | .committed | .failed => false
  | .busy | .closed | .idle | .blocked | .displaced => true

/-- Open handles, the store, the collector and the claims. -/
structure State where
  /-- Each open handle with the epoch of the store it opened. -/
  opened : List (Nat × Nat) := []
  /-- The epoch of the current store. -/
  epoch : Nat := 0
  /-- The collecting handle and the roots it captured. -/
  collector : Option (Nat × List Nat) := none
  /-- Claims the authority acknowledged. -/
  acked : List Nat := []
  /-- Claims whose blocks the current store holds. -/
  kept : List Nat := []

/-- Every handle closed, epoch 0, nothing acknowledged. -/
def initial : State := {}

/-- Whether handle `h` is open. -/
def isOpen (s : State) (h : Nat) : Bool := s.opened.any (·.1 == h)

/-- Whether handle `h` is collecting. -/
def collecting (s : State) (h : Nat) : Bool := s.collector.any (·.1 == h)

/-- Capture the acknowledged claims as roots, through `h`. Refused while `h`
is closed or a collection runs; with the lock, also while another handle is
open. -/
def begin (lock : Bool) (s : State) (h : Nat) : State × Answer :=
  if !isOpen s h then (s, .closed)
  else if s.collector.isSome then (s, .busy)
  else if lock && s.opened.any (·.1 != h) then (s, .busy)
  else ({ s with collector := some (h, s.acked) }, .ok)

/-- Finish the collection through `h`: copy the roots' blocks into a new store,
swap it in and reopen `h` on it. Other open handles stay on the old store.
`idle` unless `h` is collecting. -/
def finish (s : State) (h : Nat) : State × Answer :=
  match s.collector with
  | some (c, roots) =>
    if c = h then
      ({ s with opened := (h, s.epoch + 1) :: s.opened.filter (·.1 != h), epoch := s.epoch + 1,
                collector := none, kept := s.kept.filter (roots.contains ·) }, .ok)
    else (s, .idle)
  | none => (s, .idle)

/-- `collect h` failing at `fault`. Before the swap nothing changes. After
it, the collection is finished and `h` is failed: it is no longer open. With
`refusedReopen`, an open handle that is not collecting is failed, whatever
refused the collection, and nothing else changes. Otherwise `begin`'s refusal. -/
def collectFault (lock : Bool) (s : State) (h : Nat) : Fault → State × Answer
  | .beforeSwap => if (begin lock s h).2 = .ok then (s, .displaced) else begin lock s h
  | .afterSwap =>
    if (begin lock s h).2 = .ok then
      let done := (finish (begin lock s h).1 h).1
      ({ done with opened := done.opened.filter (·.1 != h) }, .committed)
    else begin lock s h
  | .refusedReopen =>
    if !isOpen s h then (s, .closed)
    else if collecting s h then (s, .busy)
    else ({ s with opened := s.opened.filter (·.1 != h) }, .failed)

/-- One request; `lock` is true for the reference protocol, false for the mutant.

* `open h`: with the lock, `blocked` while a collection runs; otherwise `h`
  opens on the current store, or stays as it is if already open.
* `close h`: `busy` while `h` is collecting, `closed` if it is closed.
* `retain h k`: `closed` if `h` is closed, `busy` while it is collecting;
  otherwise `k` is acknowledged, and its blocks reach the current store only
  if `h` is open on it.
* `collect h`: `begin h`, then `finish h` if that succeeded; `begin`'s answer.
* `collectFault h fault`: see `collectFault`. -/
def step (lock : Bool) (s : State) : Op → State × Answer
  | .open h =>
    if lock && s.collector.isSome then (s, .blocked)
    else if isOpen s h then (s, .ok)
    else ({ s with opened := (h, s.epoch) :: s.opened }, .ok)
  | .close h =>
    if collecting s h then (s, .busy)
    else if !isOpen s h then (s, .closed)
    else ({ s with opened := s.opened.filter (·.1 != h) }, .ok)
  | .retain h k =>
    if !isOpen s h then (s, .closed)
    else if collecting s h then (s, .busy)
    else ({ s with acked := s.acked.insert k,
                   kept := if (h, s.epoch) ∈ s.opened then s.kept.insert k else s.kept }, .ok)
  | .begin h => begin lock s h
  | .finish h => finish s h
  | .collect h =>
    let started := begin lock s h
    if started.2 = .ok then ((finish started.1 h).1, .ok) else started
  | .collectFault h fault => collectFault lock s h fault

/-- Run requests in order: the final state and every answer. -/
def run (lock : Bool) (s : State) : List Op → State × List Answer
  | [] => (s, [])
  | op :: ops =>
    let next := step lock s op
    let rest := run lock next.1 ops
    (rest.1, next.2 :: rest.2)

/-- Every open handle is on the current store. -/
abbrev NoStale (s : State) : Prop := ∀ p ∈ s.opened, p.2 = s.epoch

/-- The current store holds the blocks of every acknowledged claim. -/
abbrev AckedKept (s : State) : Prop := ∀ k ∈ s.acked, k ∈ s.kept

/-- The reference invariant: no stale handle, no lost claim and, while a
collection runs, only its handle open and every acknowledged claim a root. -/
def Inv (s : State) : Prop :=
  NoStale s ∧ AckedKept s ∧
    ∀ c roots, s.collector = some (c, roots) →
      (∀ p ∈ s.opened, p.1 = c) ∧ ∀ k ∈ s.acked, k ∈ roots

/-- The initial state satisfies the invariant. -/
theorem initial_inv : Inv initial := by
  simp [Inv, initial, NoStale, AckedKept]

/-- `begin` with the lock keeps the invariant. -/
theorem begin_inv {s : State} {h : Nat} (hs : Inv s) : Inv (begin true s h).1 := by
  obtain ⟨fresh, kept, during⟩ := hs
  simp only [begin]
  split
  · exact ⟨fresh, kept, during⟩
  · split
    · exact ⟨fresh, kept, during⟩
    · split
      · exact ⟨fresh, kept, during⟩
      · rename_i _ _ alone
        refine ⟨fresh, kept, ?_⟩
        intro c roots hc
        simp only [Option.some.injEq, Prod.mk.injEq] at hc
        obtain ⟨rfl, rfl⟩ := hc
        refine ⟨fun p hp => ?_, fun k hk => hk⟩
        simp only [Bool.true_and, Bool.not_eq_true, List.any_eq_false, bne_iff_ne, ne_eq,
          Decidable.not_not] at alone
        exact alone p hp

/-- `finish` keeps the invariant. -/
theorem finish_inv {s : State} {h : Nat} (hs : Inv s) : Inv (finish s h).1 := by
  obtain ⟨fresh, kept, during⟩ := hs
  simp only [finish]
  split
  · rename_i c roots hc
    split
    · rename_i hch
      subst hch
      obtain ⟨only, rooted⟩ := during c roots hc
      refine ⟨?_, ?_, ?_⟩
      · intro p hp
        simp only [List.mem_cons, List.mem_filter, bne_iff_ne, ne_eq] at hp
        rcases hp with rfl | ⟨hp, other⟩
        · rfl
        · exact absurd (only p hp) other
      · intro k hk
        simp only [List.mem_filter, List.contains_iff_mem]
        exact ⟨kept k hk, rooted k hk⟩
      · intro c' roots' hc'
        simp at hc'
    · exact ⟨fresh, kept, during⟩
  · exact ⟨fresh, kept, during⟩

/-- A failing collection keeps the invariant. -/
theorem collectFault_inv {s : State} {h : Nat} {fault : Fault} (hs : Inv s) :
    Inv (collectFault true s h fault).1 := by
  cases fault with
  | beforeSwap =>
    simp only [collectFault]
    split
    · exact hs
    · exact begin_inv hs
  | afterSwap =>
    simp only [collectFault]
    split
    · obtain ⟨fresh, kept, during⟩ := finish_inv (h := h) (begin_inv (h := h) hs)
      refine ⟨fun p hp => fresh p (List.mem_filter.mp hp).1, kept, ?_⟩
      intro c roots hc
      obtain ⟨only, rooted⟩ := during c roots hc
      exact ⟨fun p hp => only p (List.mem_filter.mp hp).1, rooted⟩
    · exact begin_inv hs
  | refusedReopen =>
    obtain ⟨fresh, kept, during⟩ := hs
    simp only [collectFault]
    split
    · exact ⟨fresh, kept, during⟩
    · split
      · exact ⟨fresh, kept, during⟩
      · refine ⟨fun p hp => fresh p (List.mem_filter.mp hp).1, kept, ?_⟩
        intro c roots hc
        obtain ⟨only, rooted⟩ := during c roots hc
        exact ⟨fun p hp => only p (List.mem_filter.mp hp).1, rooted⟩

/-- Every request of the reference protocol keeps the invariant. -/
theorem step_inv {s : State} {op : Op} (hs : Inv s) : Inv (step true s op).1 := by
  cases op with
  | «open» h =>
    obtain ⟨fresh, kept, during⟩ := hs
    simp only [step]
    split
    · exact ⟨fresh, kept, during⟩
    · split
      · exact ⟨fresh, kept, during⟩
      · refine ⟨?_, kept, ?_⟩
        · intro p hp
          simp only [List.mem_cons] at hp
          rcases hp with rfl | hp
          · rfl
          · exact fresh p hp
        · intro c roots hc
          simp_all
  | close h =>
    obtain ⟨fresh, kept, during⟩ := hs
    simp only [step]
    split
    · exact ⟨fresh, kept, during⟩
    · split
      · exact ⟨fresh, kept, during⟩
      · refine ⟨fun p hp => fresh p (List.mem_filter.mp hp).1, kept, ?_⟩
        intro c roots hc
        obtain ⟨only, rooted⟩ := during c roots hc
        exact ⟨fun p hp => only p (List.mem_filter.mp hp).1, rooted⟩
  | retain h k =>
    obtain ⟨fresh, kept, during⟩ := hs
    simp only [step]
    split
    · exact ⟨fresh, kept, during⟩
    · split
      · exact ⟨fresh, kept, during⟩
      · rename_i isopen notcoll
        simp only [Bool.not_eq_true', Bool.not_eq_false] at isopen
        obtain ⟨p, hp, hph⟩ := List.any_eq_true.mp isopen
        simp only [beq_iff_eq] at hph
        have current : (h, s.epoch) ∈ s.opened := by
          have := fresh p hp
          rw [← hph, ← this]
          exact hp
        refine ⟨fresh, ?_, ?_⟩
        · intro x hx
          simp only [current, ite_true, List.mem_insert_iff] at hx ⊢
          rcases hx with rfl | hx
          · exact .inl rfl
          · exact .inr (kept x hx)
        · intro c roots hc
          exfalso
          apply notcoll
          have hc' : s.collector = some (c, roots) := hc
          have same : h = c := hph.symm.trans ((during c roots hc').1 p hp)
          simp [collecting, hc', same]
  | begin h => exact begin_inv hs
  | finish h => exact finish_inv hs
  | collect h =>
    simp only [step]
    split
    · exact finish_inv (begin_inv hs)
    · exact begin_inv hs
  | collectFault h fault => exact collectFault_inv hs

/-- Every run of the reference protocol keeps the invariant. -/
theorem run_inv (ops : List Op) {s : State} (hs : Inv s) : Inv (run true s ops).1 := by
  induction ops generalizing s with
  | nil => exact hs
  | cons op ops ih => exact ih (step_inv hs)

/-- With the lock, every open handle is on the current store, after any run. -/
theorem no_stale_handle (ops : List Op) : NoStale (run true initial ops).1 :=
  (run_inv ops initial_inv).1

/-- With the lock, the current store holds every acknowledged claim, after any run. -/
theorem acked_kept (ops : List Op) : AckedKept (run true initial ops).1 :=
  (run_inv ops initial_inv).2.1

/-- A `begin` that does not answer `ok` changes nothing. -/
theorem begin_unchanged {lock : Bool} {s : State} {h : Nat} :
    (begin lock s h).2 ≠ .ok → (begin lock s h).1 = s := by
  unfold begin
  split
  · intro; rfl
  · split
    · intro; rfl
    · split
      · intro; rfl
      · intro hne; exact absurd rfl hne

/-- A `finish` that does not answer `ok` changes nothing. -/
theorem finish_unchanged {s : State} {h : Nat} :
    (finish s h).2 ≠ .ok → (finish s h).1 = s := by
  unfold finish
  split
  · split
    · intro hne; exact absurd rfl hne
    · intro; rfl
  · intro; rfl

/-- No-change errors leave the store unchanged: every refused request,
`displaced` included, leaves the whole state as it was, with or without the
lock. -/
theorem refusal_unchanged (lock : Bool) (s : State) (op : Op) :
    (step lock s op).2.refuses → (step lock s op).1 = s := by
  intro refused
  have notOk : (step lock s op).2 ≠ .ok := fun e => by
    rw [e] at refused; exact absurd refused (by decide)
  revert refused notOk
  cases op with
  | «open» h =>
    simp only [step]
    split
    · intros; rfl
    · split
      · intros; rfl
      · intro _ hne; exact absurd rfl hne
  | close h =>
    simp only [step]
    split
    · intros; rfl
    · split
      · intros; rfl
      · intro _ hne; exact absurd rfl hne
  | retain h k =>
    simp only [step]
    split
    · intros; rfl
    · split
      · intros; rfl
      · intro _ hne; exact absurd rfl hne
  | begin h => intro _ hne; exact begin_unchanged hne
  | finish h => intro _ hne; exact finish_unchanged hne
  | collect h =>
    simp only [step]
    split
    · intro _ hne; exact absurd rfl hne
    · rename_i started; intros; exact begin_unchanged started
  | collectFault h fault =>
    cases fault <;> simp only [step, collectFault] <;> split
    · intros; rfl
    · rename_i started; intros; exact begin_unchanged started
    · intro r; simp [Answer.refuses] at r
    · rename_i started; intros; exact begin_unchanged started
    · intros; rfl
    · split
      · intros; rfl
      · intro r; simp [Answer.refuses] at r

/-- The store: its epoch, the claims it holds and the claims acknowledged. -/
def SameStore (s t : State) : Prop := s.epoch = t.epoch ∧ s.kept = t.kept ∧ s.acked = t.acked

/-- `begin` never answers `failed`. -/
theorem begin_not_failed {lock : Bool} {s : State} {h : Nat} :
    (begin lock s h).2 ≠ .failed := by
  unfold begin
  split
  · intro e; cases e
  · split
    · intro e; cases e
    · split
      · intro e; cases e
      · intro e; cases e

/-- A `failed` collection leaves the store and the collector unchanged, and
fails only its own handle. -/
theorem failed_keeps_store {lock : Bool} {s : State} {h : Nat} {fault : Fault}
    (hf : (collectFault lock s h fault).2 = .failed) :
    SameStore (collectFault lock s h fault).1 s ∧
      (collectFault lock s h fault).1.collector = s.collector ∧
      isOpen (collectFault lock s h fault).1 h = false := by
  cases fault with
  | beforeSwap =>
    simp only [collectFault] at hf
    split at hf
    · cases hf
    · exact absurd hf begin_not_failed
  | afterSwap =>
    simp only [collectFault] at hf
    split at hf
    · cases hf
    · exact absurd hf begin_not_failed
  | refusedReopen =>
    simp only [collectFault] at hf ⊢
    split at hf
    · cases hf
    · split at hf
      · cases hf
      · rename_i notClosed notCollecting
        simp only [notClosed, notCollecting, Bool.false_eq_true, ↓reduceIte]
        refine ⟨⟨rfl, rfl, rfl⟩, by first | rfl | trivial, ?_⟩
        simp only [isOpen, List.any_eq_false, List.mem_filter, bne_iff_ne, ne_eq, beq_iff_eq]
        intro p hp
        exact hp.2

/-- `begin` never answers `committed`. -/
theorem begin_not_committed {lock : Bool} {s : State} {h : Nat} :
    (begin lock s h).2 ≠ .committed := by
  unfold begin
  split
  · intro e; cases e
  · split
    · intro e; cases e
    · split
      · intro e; cases e
      · intro e; cases e

/-- A `begin` that answers `ok` only names the collector and its roots. -/
theorem begin_ok {lock : Bool} {s : State} {h : Nat} :
    (begin lock s h).2 = .ok → (begin lock s h).1 = { s with collector := some (h, s.acked) } := by
  unfold begin
  split
  · intro e; cases e
  · split
    · intro e; cases e
    · split
      · intro e; cases e
      · intro; rfl

/-- A `committed` collection swapped: the store's epoch advanced, and the
collector's handle is no longer open. -/
theorem committed_swapped {lock : Bool} {s : State} {h : Nat} {fault : Fault}
    (hc : (collectFault lock s h fault).2 = .committed) :
    (collectFault lock s h fault).1.epoch = s.epoch + 1 ∧
      isOpen (collectFault lock s h fault).1 h = false := by
  cases fault with
  | beforeSwap =>
    simp only [collectFault] at hc
    split at hc
    · cases hc
    · exact absurd hc begin_not_committed
  | afterSwap =>
    simp only [collectFault] at hc ⊢
    split at hc
    · rename_i started
      simp only [started, ↓reduceIte, begin_ok started]
      refine ⟨by simp [finish], ?_⟩
      simp only [isOpen, List.any_eq_false, List.mem_filter, bne_iff_ne, ne_eq, beq_iff_eq]
      intro p hp
      exact hp.2
    · exact absurd hc begin_not_committed
  | refusedReopen =>
    simp only [collectFault] at hc
    split at hc
    · cases hc
    · split at hc
      · cases hc
      · cases hc

/-- A second handle retains a claim after the collector captured the roots. -/
def claimAfterRootCapture : List Op := [.open 0, .open 1, .begin 0, .retain 1 0, .finish 0]

/-- A second handle outlives the swap and retains a claim into the old store. -/
def handleOutlivesSwap : List Op := [.open 0, .open 1, .begin 0, .finish 0, .retain 1 0]

/-- Without the lock, a claim acknowledged after root capture loses its
blocks, and the second handle is left on the old store. -/
theorem mutant_claim_after_root_capture :
    ¬AckedKept (run false initial claimAfterRootCapture).1 ∧
      ¬NoStale (run false initial claimAfterRootCapture).1 := by
  decide

/-- Without the lock, a handle outlives the swap, and a claim through it is
acknowledged but its blocks are lost. -/
theorem mutant_handle_outlives_swap :
    ¬AckedKept (run false initial handleOutlivesSwap).1 ∧
      ¬NoStale (run false initial handleOutlivesSwap).1 := by
  decide

end Collection

/-! ## Vectors -/

open ModelCheck (Json)

/-- A binding's name in the vectors. -/
private def Binding.name : Binding → String
  | .exact => "exact" | .otherCandidate => "other-candidate" | .otherBase => "other-base"

/-- A promotion result's name in the vectors. -/
private def Promotion.name : Promotion → String
  | .promoted => "promoted" | .missing => "missing" | .unbound => "unbound"
  | .unsupported => "unsupported" | .rejected => "rejected" | .stale => "stale"
  | .moved => "moved"

/-- Roles as an array of their names. -/
private def roles (rs : List Role) : Json := .arr (rs.map fun r => .str r.name)

/-- A check outcome as the vectors expect it. -/
private def expect : Outcome → Json
  | .accepted => .obj [("outcome", .str "accepted")]
  | .rejected => .obj [("outcome", .str "rejected")]
  | .mismatch => .obj [("outcome", .str "mismatch")]
  | .missing rs => .obj [("outcome", .str "missing"), ("missing", roles rs)]

/-- A check of a store without the `absent` blocks. -/
private def checkCase (label : String) (absent : List Role) (pins kernel : Bool) : Json :=
  .obj [("case", .str label), ("absent", roles absent), ("pins", .bool pins),
    ("kernel", .bool kernel), ("expect", expect (check (fun r => !absent.contains r) pins kernel))]

/-- A full store, collected after the head moved and the arena closed. -/
private def retentionCase (label : String) (retained kernel : Bool) : Json :=
  .obj [("case", .str label), ("retained", .bool retained), ("kernel", .bool kernel),
    ("expect", expect (check (collect (liveAfter retained) fun _ => true) true kernel))]

/-- A promotion attempt and the model's decision. -/
private def promoteCase (label : String) (observed present : Bool) (binding : Binding)
    (edit : Edit) (proof unmoved : Bool) : Json :=
  .obj [("case", .str label), ("observed", .bool observed), ("present", .bool present),
    ("binding", .str binding.name),
    ("edit", .str (match edit with | .theory => "theory" | .code => "code")),
    ("proof", .bool proof), ("unmoved", .bool unmoved),
    ("expect", .str (promote observed present binding edit proof unmoved).name)]

namespace Refs

/-- The upgrades the vectors' old kernel certifies: from checker 0 to checker 1 only. -/
private def vectorCertified (a b : Nat) : Bool := a == 0 && b == 1

/-- The checker ref's name in the vector cases. -/
private def checkerRef : Nat := 0

/-- A data ref's name in the vector cases. -/
private def libraryRef : Nat := 1

/-- A ref name as the vectors spell it. -/
private def nameJson (name : Nat) : Json :=
  .str (if name = checkerRef then "checker" else "library")

/-- A request as the vectors spell it. -/
private def Op.json : Op → Json
  | .publish name expected target =>
    .obj [("op", .str "publish"), ("name", nameJson name), ("expected", .num expected),
      ("target", .num target)]
  | .install name target =>
    .obj [("op", .str "install"), ("name", nameJson name), ("target", .num target)]
  | .promote name head candidate =>
    .obj [("op", .str "promote"), ("name", nameJson name),
      ("head", .obj [("target", .num head.target), ("generation", .num head.generation)]),
      ("candidate", .num candidate)]
  | .reopen => .obj [("op", .str "reopen")]

/-- An answer as the vectors spell it. -/
private def Answer.name : Answer → String
  | .ok g => s!"ok {g}" | .stale g => s!"stale {g}" | .protected => "protected"
  | .promoted g => s!"promoted {g}" | .refused => "refused" | .reopened => "reopened"

/-- Requests from no refs, with every answer and the final checker and library refs. -/
private def vector (label : String) (ops : List Op) : Json :=
  let (s, answers) := run vectorCertified empty ops
  let final := [checkerRef, libraryRef].filterMap fun name => (s name).map fun r =>
    Json.obj [("name", nameJson name),
      ("kind", .str (match r.kind with | .data => "data" | .checker => "checker")),
      ("target", .num r.target), ("generation", .num r.generation)]
  .obj [("case", .str label), ("ops", .arr (ops.map Op.json)),
    ("results", .arr (answers.map fun a => .str a.name)), ("final", .arr final)]

/-- The ref cases. Targets: 0 the base checker manifest, 1 a certified
candidate, 2 a hostile candidate, 10 and 11 two library commits. -/
private def vectors : List Json :=
  let checker := checkerRef
  let library := libraryRef
  [vector "bootstrap-then-promote" [.install checker 0, .promote checker ⟨0, 1⟩ 1],
   vector "publish-refuses-checker"
     [.install checker 0, .publish checker 0 10, .publish checker 1 1, .publish checker 2 2,
      .reopen, .publish checker 1 1],
   vector "install-once"
     [.install checker 0, .install checker 1, .reopen, .install checker 2,
      .promote checker ⟨0, 1⟩ 1, .install checker 0],
   vector "uncertified-promote-refused" [.install checker 0, .promote checker ⟨0, 1⟩ 2],
   vector "stale-promote"
     [.install checker 0, .promote checker ⟨0, 1⟩ 1, .promote checker ⟨0, 1⟩ 1, .reopen,
      .promote checker ⟨0, 1⟩ 2],
   vector "data-ref-is-not-a-checker"
     [.publish library 0 0, .install library 0, .promote library ⟨0, 1⟩ 1,
      .publish library 1 10],
   vector "names-are-independent"
     [.install checker 0, .publish library 0 10, .publish library 1 11,
      .promote checker ⟨0, 1⟩ 1, .publish library 2 10]]

end Refs

namespace Collection

/-- A request as the vectors spell it. -/
private def Op.json : Op → Json
  | .open h => .obj [("op", .str "open"), ("handle", .num h)]
  | .close h => .obj [("op", .str "close"), ("handle", .num h)]
  | .retain h k => .obj [("op", .str "retain"), ("handle", .num h), ("claim", .num k)]
  | .begin h => .obj [("op", .str "begin"), ("handle", .num h)]
  | .finish h => .obj [("op", .str "finish"), ("handle", .num h)]
  | .collect h => .obj [("op", .str "collect"), ("handle", .num h)]
  | .collectFault h fault =>
    .obj [("op", .str "collect"), ("handle", .num h),
      ("fault", .str (match fault with
        | .beforeSwap => "before-swap" | .afterSwap => "after-swap"
        | .refusedReopen => "refused-reopen"))]

/-- An answer as the vectors spell it. -/
private def Answer.name : Answer → String
  | .ok => "ok" | .busy => "busy" | .closed => "closed" | .idle => "idle"
  | .blocked => "blocked" | .displaced => "displaced" | .committed => "committed"
  | .failed => "failed"

/-- Naturals in increasing order. -/
private def sorted (ns : List Nat) : Json := .arr ((ns.mergeSort (· ≤ ·)).map .num)

/-- Every answer, and the acknowledged claims, the claims the current store
holds and the handles open on an old store at the end. -/
private def outcome (lock : Bool) (ops : List Op) : Json :=
  let (s, answers) := run lock initial ops
  .obj [("results", .arr (answers.map fun a => .str a.name)), ("acked", sorted s.acked),
    ("kept", sorted s.kept), ("stale", sorted ((s.opened.filter (·.2 != s.epoch)).map (·.1)))]

/-- A reference case. -/
private def vector (label : String) (ops : List Op) : Json :=
  .obj [("case", .str label), ("ops", .arr (ops.map Op.json)), ("expect", outcome true ops)]

/-- A counterexample to the mutant, with the reference outcome on the same requests. -/
private def mutantVector (label : String) (ops : List Op) : Json :=
  .obj [("case", .str label), ("ops", .arr (ops.map Op.json)), ("mutant", outcome false ops),
    ("reference", outcome true ops)]

/-- The reference cases; none of them waits in `open`. -/
private def vectors : List Json :=
  [vector "alone" [.open 0, .retain 0 0, .collect 0],
   vector "second-handle-busy" [.open 0, .open 1, .retain 1 0, .collect 0, .close 1, .collect 0],
   vector "reader-closes-then-collect" [.open 0, .open 1, .close 1, .collect 0],
   vector "retain-after-collect"
     [.open 0, .collect 0, .open 1, .retain 1 1, .close 1, .collect 0]]

/-- Collections failing on either side of the swap: a refusal changes
nothing and leaves the handle open; after `committed` the handle is failed,
and a fresh handle sees the collection; after `failed` the handle is failed,
and nothing changed. -/
private def faultVectors : List Json :=
  [vector "displaced-before-swap"
     [.open 0, .retain 0 0, .collectFault 0 .beforeSwap, .retain 0 1, .collect 0],
   vector "committed-after-swap"
     [.open 0, .retain 0 0, .collectFault 0 .afterSwap, .retain 0 1, .open 1, .retain 1 1,
      .collect 1],
   vector "busy-outranks-fault"
     [.open 0, .open 1, .collectFault 0 .afterSwap, .close 1, .collectFault 0 .beforeSwap,
      .collectFault 0 .afterSwap, .retain 0 2],
   vector "refused-then-reopen-fails"
     [.open 0, .retain 0 0, .open 1, .collectFault 0 .refusedReopen, .retain 0 1, .retain 1 1,
      .close 1, .open 2, .collectFault 2 .refusedReopen, .open 3, .collect 3]]

/-- The mutant's counterexamples. -/
private def mutantVectors : List Json :=
  [mutantVector "claim-after-root-capture" claimAfterRootCapture,
   mutantVector "handle-outlives-swap" handleOutlivesSwap]

end Collection

/-- The vectors; every expected outcome is computed by the model. -/
def document (_ : Nat) : Json :=
  .obj [("witness", roles witness),
    ("check", .arr [
      checkCase "accepted" [] true true,
      checkCase "rejected" [] true false,
      checkCase "mismatch" [] false true,
      checkCase "missing-proof" [.proof] true true,
      checkCase "missing-beats-reject" [.import] true false,
      checkCase "missing-beats-mismatch" [.syntax] false true,
      checkCase "two-missing" [.proof, .import] true true,
      checkCase "missing-commit" [.commit] true true]),
    ("retention", .arr [
      retentionCase "retained" true true,
      retentionCase "retained-rejected" true false,
      retentionCase "unretained" false true]),
    ("promote", .arr [
      promoteCase "certified" true true .exact .theory true true,
      promoteCase "unrelated-candidate" true true .otherCandidate .theory true true,
      promoteCase "unrelated-base" true true .otherBase .theory true true,
      promoteCase "invalid-proof" true true .exact .theory false true,
      promoteCase "code-edit" true true .exact .code true true,
      promoteCase "missing-certificate" true false .exact .theory true true,
      promoteCase "unrelated-and-invalid" true true .otherCandidate .theory false true,
      promoteCase "moved-during-certification" true true .exact .theory true false,
      promoteCase "stale-head" false true .exact .theory true true,
      promoteCase "stale-and-missing" false false .exact .theory true true,
      promoteCase "stale-and-unrelated" false true .otherCandidate .theory true true,
      promoteCase "stale-and-unrelated-base" false true .otherBase .theory true true,
      promoteCase "stale-and-invalid" false true .exact .theory false true,
      promoteCase "stale-and-code-edit" false true .exact .code true true,
      promoteCase "moved-and-missing" true false .exact .theory true false,
      promoteCase "moved-and-unrelated" true true .otherBase .theory true false,
      promoteCase "moved-and-invalid" true true .exact .theory false false]),
    ("refs", .arr Refs.vectors),
    ("collect", .arr Collection.vectors),
    ("collect-mutant", .arr Collection.mutantVectors),
    ("collect-fault", .arr Collection.faultVectors)]

end ProverArena
