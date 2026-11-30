import ModelCheck

/-!
# Checked export

CIDs are natural numbers. DFS runs from adjacency lists with an explicit
stack of jobs and a cache of closed nodes. The execution fuel bounds the
model; Rust has resource budgets. Grant decisions, byte verification and
scratch-file flush results enter the publication and bridge models as
observations.
-/

namespace CheckedExport

def height : List Nat → Nat
  | [] => 0
  | suffix :: rest => max suffix (height rest)

def fits (limit depth : Nat) (suffixes : List Nat) : Bool :=
  decide (depth + height suffixes ≤ limit)

/-- At a closed node, checking its height checks every suffix at the new depth. -/
theorem fits_all (limit depth : Nat) (suffixes : List Nat) :
    fits limit depth suffixes = true ↔
      depth ≤ limit ∧ ∀ length ∈ suffixes, depth + length ≤ limit := by
  have bound : depth + height suffixes ≤ limit ↔
      depth ≤ limit ∧ ∀ length ∈ suffixes, depth + length ≤ limit := by
    induction suffixes with
    | nil => simp [height]
    | cons n rest ih =>
      have step : depth + max n (height rest) ≤ limit ↔
          depth + n ≤ limit ∧ depth + height rest ≤ limit := by omega
      rw [height, step, ih]
      simp only [List.mem_cons]
      constructor
      · rintro ⟨hn, hd, hr⟩
        refine ⟨hd, ?_⟩
        intro length member
        rcases member with same | other
        · simpa [same] using hn
        · exact hr length other
      · rintro ⟨hd, hall⟩
        exact ⟨hall n (Or.inl rfl), hd, fun length member => hall length (Or.inr member)⟩
  exact ⟨fun h => bound.mp (of_decide_eq_true h), fun h => decide_eq_true (bound.mpr h)⟩

abbrev Graph := Nat → List Nat
abbrev Cache := Nat → Option Nat

/-- Lengths of paths obtained by following actual graph edges. -/
inductive Path (graph : Graph) : Nat → Nat → Prop where
  | here (node : Nat) : Path graph node 0
  | edge {node child length : Nat} :
      child ∈ graph node → Path graph child length → Path graph node (length + 1)

def Sound (graph : Graph) (cache : Cache) : Prop :=
  ∀ node bound, cache node = some bound →
    Path graph node bound ∧ ∀ length, Path graph node length → length ≤ bound

theorem height_zero_or_member (lengths : List Nat) :
    height lengths = 0 ∨ height lengths ∈ lengths := by
  induction lengths with
  | nil => exact Or.inl rfl
  | cons n rest ih =>
    by_cases hn : height rest ≤ n
    · exact Or.inr (by simp [height, Nat.max_eq_left hn])
    · have hr : n ≤ height rest := by omega
      rw [height, Nat.max_eq_right hr]
      exact ih.imp_right (List.mem_cons_of_mem n)

def childHeight (cache : Cache) (child : Nat) : Nat :=
  (cache child).getD 0 + 1

def closeHeight (graph : Graph) (cache : Cache) (node : Nat) : Nat :=
  height ((graph node).map (childHeight cache))

def storeHeight (cache : Cache) (node bound : Nat) : Cache :=
  fun key => if key == node then some bound else cache key

/-- A close operation summarizes every child path of the actual adjacency list. -/
theorem close_sound {graph : Graph} {cache : Cache} {node : Nat}
    (sound : Sound graph cache) (closed : (graph node).all (fun c => (cache c).isSome) = true) :
    Sound graph (storeHeight cache node (closeHeight graph cache node)) := by
  intro key bound stored
  by_cases same : key = node
  · subst key
    simp [storeHeight] at stored
    subst bound
    constructor
    · obtain zero | attained := height_zero_or_member ((graph node).map (childHeight cache))
      · change height ((graph node).map (childHeight cache)) = 0 at zero
        unfold closeHeight
        rw [zero]
        exact .here node
      · obtain ⟨child, member, greatest⟩ := List.mem_map.mp attained
        have present := List.all_eq_true.mp closed child member
        cases read : cache child with
        | none => simp [read] at present
        | some h =>
          have exactHeight : h + 1 = closeHeight graph cache node := by
            simpa [childHeight, closeHeight, read] using greatest
          rw [← exactHeight]
          exact .edge member (sound child h read).1
    · intro length path
      cases path with
      | here => exact Nat.zero_le _
      | @edge _ child n member tail =>
        have present := List.all_eq_true.mp closed child member
        cases read : cache child with
        | none => simp [read] at present
        | some h =>
          have childBound := (sound child h read).2 n tail
          have mapped : childHeight cache child ∈ (graph node).map (childHeight cache) :=
            List.mem_map.mpr ⟨child, member, rfl⟩
          have fitsSelf : fits (closeHeight graph cache node) 0
              ((graph node).map (childHeight cache)) = true := by simp [fits, closeHeight]
          have maxBound := ((fits_all _ _ _).mp fitsSelf).2 _ mapped
          simp [childHeight, read] at maxBound
          omega
  · have read : cache key = some bound := by simpa [storeHeight, same] using stored
    exact sound key bound read

inductive Job where
  | enter (node depth : Nat)
  | close (node depth : Nat)
  deriving DecidableEq

structure Walk where
  pending : List Job
  active : List Nat
  cache : Cache

/-- Enter expands graph edges, or checks a cached suffix. Close caches child heights. -/
def step (graph : Graph) (limit : Nat) (walk : Walk) : Option Walk :=
  match walk.pending with
  | [] => some walk
  | .enter node depth :: rest =>
    if walk.active.contains node then none
    else
      match walk.cache node with
      | some suffix =>
        if depth + suffix ≤ limit then some { walk with pending := rest } else none
      | none =>
        if depth ≤ limit then
          some { walk with
            pending := (graph node).map (fun child => .enter child (depth + 1)) ++
              .close node depth :: rest
            active := node :: walk.active }
        else none
  | .close node depth :: rest =>
    let suffix := closeHeight graph walk.cache node
    if (graph node).all (fun c => (walk.cache c).isSome) && decide (depth + suffix ≤ limit) then
      some { pending := rest, active := walk.active.drop 1, cache := storeHeight walk.cache node suffix }
    else none

theorem step_preserves_cache {graph : Graph} {limit : Nat} {before after : Walk}
    (sound : Sound graph before.cache) (stepped : step graph limit before = some after) :
    Sound graph after.cache := by
  unfold step at stepped
  split at stepped
  · cases stepped
    exact sound
  · split at stepped
    · contradiction
    · split at stepped <;> split at stepped <;> cases stepped <;> exact sound
  · dsimp only at stepped
    split at stepped
    · rename_i valid
      cases stepped
      exact close_sound sound (Bool.and_eq_true_iff.mp valid).1
    · contradiction

theorem active_entry_fails (graph : Graph) (limit node depth : Nat) (walk : Walk)
    (rest : List Job) (job : walk.pending = .enter node depth :: rest)
    (back : walk.active.contains node = true) : step graph limit walk = none := by
  simp [step, job, List.contains_iff_mem.mp back]

def run (graph : Graph) (limit : Nat) : Nat → Walk → Option Walk
  | 0, walk => if walk.pending.isEmpty then some walk else none
  | fuel + 1, walk => (step graph limit walk).bind (run graph limit fuel)

theorem run_preserves_cache (graph : Graph) (limit fuel : Nat) (before after : Walk)
    (sound : Sound graph before.cache) (finished : run graph limit fuel before = some after) :
    Sound graph after.cache := by
  induction fuel generalizing before with
  | zero =>
    simp only [run] at finished
    split at finished <;> cases finished
    exact sound
  | succ fuel ih =>
    cases stepped : step graph limit before with
    | none => simp [run, stepped] at finished
    | some next =>
      exact ih next (step_preserves_cache sound stepped) (by simpa [run, stepped] using finished)

def initial (root : Nat) : Walk := ⟨[.enter root 0], [], fun _ => none⟩

def accepts (graph : Graph) (limit fuel root : Nat) : Bool :=
  match (run graph limit fuel (initial root)).bind (fun walk => walk.cache root) with
  | some bound => bound ≤ limit
  | none => false

/-- An accepted DFS run bounds every path from its root, including shared suffixes. -/
theorem accepted_bounds_paths (graph : Graph) (limit fuel root length : Nat)
    (ok : accepts graph limit fuel root = true) (path : Path graph root length) :
    length ≤ limit := by
  cases finished : run graph limit fuel (initial root) with
  | none => simp [accepts, finished] at ok
  | some result =>
    cases cached : result.cache root with
    | none => simp [accepts, finished, cached] at ok
    | some bound =>
      have sound := run_preserves_cache graph limit fuel (initial root) result
        (by simp [Sound, initial]) finished
      have room : bound ≤ limit := of_decide_eq_true (by simpa [accepts, finished, cached] using ok)
      exact Nat.le_trans ((sound root bound cached).2 length path) room

theorem rejects_overlong_path (graph : Graph) (limit fuel root length : Nat)
    (path : Path graph root length) (tooDeep : limit < length) :
    accepts graph limit fuel root = false := by
  cases h : accepts graph limit fuel root with
  | false => rfl
  | true => have bound := accepted_bounds_paths graph limit fuel root length h path
            omega

def discoveryOnly (limit : Nat) (seen : List Nat) : List (Nat × Nat) → Bool
  | [] => true
  | (node, depth) :: rest =>
    if seen.contains node then discoveryOnly limit seen rest
    else depth ≤ limit && discoveryOnly limit (node :: seen) rest

-- 0 → [1, 2], 2 → 3 → 1, 1 → 4. Node 1 is first read at depth 1.
def visits : List (Nat × Nat) := [(0, 0), (1, 1), (4, 2), (2, 1), (3, 2), (1, 3)]

def sharedGraph : Graph
  | 0 => [1, 2]
  | 1 => [4]
  | 2 => [3]
  | 3 => [1]
  | _ => []

def sharedFits (limit : Nat) : Bool := accepts sharedGraph limit 11 0

/-- Discovery-only accepts both the overlong revisit and its hidden suffix. -/
theorem discovery_misses_shared :
    discoveryOnly 2 [] visits = true ∧ sharedFits 2 = false ∧
    discoveryOnly 3 [] visits = true ∧ sharedFits 3 = false ∧ sharedFits 4 = true := by decide

inductive Failure where
  | denied | absent | missingDependency | incomplete | corrupt

structure Response where
  code : String
  message : String

def conceal : Failure → Response
  | .denied | .absent | .missingDependency => ⟨"unavailable", "object unavailable"⟩
  | .incomplete => ⟨"incomplete", "incomplete closure"⟩
  | .corrupt => ⟨"corrupt", "invalid block or evidence"⟩

theorem conceal_equal : conceal .denied = conceal .absent := rfl

theorem conceal_dependency : conceal .denied = conceal .missingDependency := rfl

structure Stage where
  archive : Nat
  verified : Bool
  flushed : Bool

/-- Publication is the first link of a verified, flushed scratch archive. -/
def publish (destination : Option Nat) (stage : Stage) : Option Nat :=
  match destination with
  | some previous => some previous
  | none => if stage.verified && stage.flushed then some stage.archive else none

theorem failure_publishes_nothing (stage : Stage)
    (failed : stage.verified = false ∨ stage.flushed = false) :
    publish none stage = none := by
  rcases failed with h | h <;> simp [publish, h]

theorem occupied_preserved (old : Nat) (stage : Stage) :
    publish (some old) stage = some old := rfl

inductive Claim where
  | selectedRecordsOnly
  | completeVisibleSet (evidence : Option Nat)

def completeness : Claim → Option Nat
  | .selectedRecordsOnly => none
  | .completeVisibleSet evidence => evidence

theorem selection_is_not_completeness : completeness .selectedRecordsOnly = none := rfl

theorem completeness_requires_evidence (claim : Claim) (proof : Nat)
    (complete : completeness claim = some proof) :
    claim = .completeVisibleSet (some proof) := by
  cases claim <;> simp_all [completeness]

abbrev VerifiedArchive := Nat → Bool

structure Bridge where
  inventory : List Nat
  checked : VerifiedArchive
  scratch : List Nat

/-- Open only after checking the receipt and verifying every declared block. -/
def openBridge (receiptValid : Bool) (inventory : List Nat)
    (authorizedAndVerified : VerifiedArchive) : Option Bridge :=
  if receiptValid && inventory.all authorizedAndVerified then
    some ⟨inventory, authorizedAndVerified, []⟩
  else none

theorem opened_bridge_invariant (receiptValid : Bool) (inventory : List Nat)
    (checked : VerifiedArchive) (bridge : Bridge)
    (opened : openBridge receiptValid inventory checked = some bridge) :
    receiptValid = true ∧ bridge.inventory = inventory ∧ bridge.scratch = [] ∧
      ∀ key ∈ inventory, bridge.checked key = true := by
  unfold openBridge at opened
  split at opened
  · rename_i valid
    cases opened
    obtain ⟨receipt, checkedAll⟩ := Bool.and_eq_true_iff.mp valid
    exact ⟨receipt, rfl, rfl, List.all_eq_true.mp checkedAll⟩
  · contradiction

def readInput (bridge : Bridge) (live : Nat → Bool) (key : Nat) : Bool :=
  bridge.inventory.contains key && bridge.checked key && live key

def writeScratch (bridge : Bridge) (key : Nat) : Bridge :=
  { bridge with scratch := key :: bridge.scratch }

def invokesKernel (bridge : Bridge) (live : Nat → Bool) (required : List Nat) : Bool :=
  required.all (readInput bridge live)

theorem read_only_declared_verified {bridge : Bridge} {live : Nat → Bool} {key : Nat}
    (read : readInput bridge live key = true) :
    key ∈ bridge.inventory ∧ bridge.checked key = true ∧ live key = true := by
  simpa [readInput, and_assoc] using read

theorem invalid_input_prevents_open (receiptValid : Bool) (inventory : List Nat)
    (checked : VerifiedArchive) (key : Nat) (declared : key ∈ inventory)
    (invalid : checked key = false) :
    openBridge receiptValid inventory checked = none := by
  have failed : inventory.all checked = false := by
    cases h : inventory.all checked with
    | false => rfl
    | true => simp [List.all_eq_true.mp h key declared] at invalid
  simp [openBridge, failed]

theorem kernel_requires_verified_inputs {bridge : Bridge} {live : Nat → Bool}
    {required : List Nat} (runs : invokesKernel bridge live required = true) (key : Nat)
    (needed : key ∈ required) :
    key ∈ bridge.inventory ∧ bridge.checked key = true ∧ live key = true :=
  read_only_declared_verified (List.all_eq_true.mp runs key needed)

theorem scratch_cannot_supply_input (bridge : Bridge) (live : Nat → Bool) (written key : Nat) :
    readInput (writeScratch bridge written) live key = readInput bridge live key := rfl

theorem no_kernel_on_missing {bridge : Bridge} {live : Nat → Bool} {required : List Nat}
    {key : Nat} (needed : key ∈ required) (missing : readInput bridge live key = false) :
    invokesKernel bridge live required = false := by
  cases h : invokesKernel bridge live required with
  | false => rfl
  | true => simp [List.all_eq_true.mp h key needed] at missing

def document (_ : Nat) : ModelCheck.Json :=
  .obj [
    ("depth", .arr (([2, 3, 4] : List Nat).map fun limit => .obj [
      ("limit", .num limit), ("accepted", .bool (sharedFits limit)),
      ("discovery_only", .bool (discoveryOnly limit [] visits))])),
    ("concealed", .obj [("code", .str (conceal .denied).code),
      ("message", .str (conceal .denied).message)]),
    ("published_on_failure", .bool (publish none ⟨0, false, true⟩).isSome),
    ("occupied_preserved", .bool (publish (some 0) ⟨1, true, true⟩ == some 0)),
    ("corrupt_input_opens", .bool (openBridge true [0, 1] (· == 0)).isSome),
    ("selected_implies_complete", .bool (completeness .selectedRecordsOnly).isSome),
    ("kernel_with_undeclared_input", .bool (((openBridge true [0] (fun _ => true)).map (fun bridge =>
      invokesKernel (writeScratch bridge 1) (fun _ => true) [0, 1])).getD false))
  ]

end CheckedExport
