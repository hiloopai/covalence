import ModelCheck

/-!
# Checked disk hits and offline copy publication

The model starts at the decoded-row boundary. `name` includes the codec and
digest; collision freedom, SQLite and zstd are not implemented in Lean. A
cache miss (including a damaged row) may fall through, but a hit releases no
bytes without a live check and the same partition. The verifier compares
decoded output with the actual checked source payload, not just its name.

Reachability is the reflexive-transitive closure of the supplied root/edge
relation. Coverage is an explicit precondition on the profile's decoder and
the completed walk; a partial walk cannot certify a copy. Publication is
modeled as offering a separate provider, not modifying the source or
changing an active generation. Filesystem crash durability is out of scope.

The omission report subtracts the walked inventory identities from a complete,
authorized inventory of the same stable source snapshot. The caller supplies
those premises (and the identity map, if physical blobs have logical aliases).
Missing inventory is unknown, not an empty report. Omission is not a GC claim.
-/

namespace CacheCompaction

/-- Return a disk hit only after the live, partition and byte-name checks. -/
def hit [DecidableEq Key] (name : Bytes → Key) (live same : Bool)
    (key : Key) (row : Option Bytes) : Option Bytes := do
  let data ← row
  if live && same && decide (name data = key) then some data else none

/-- No cache hit releases bytes under a different name or outside the live partition. -/
theorem hit_checks_name [DecidableEq Key] (name : Bytes → Key) {live same : Bool}
    {key : Key} {row : Option Bytes} {bytes : Bytes}
    (found : hit name live same key row = some bytes) :
    live = true ∧ same = true ∧ name bytes = key := by
  cases row with
  | none => simp [hit] at found
  | some data =>
    simp [hit] at found
    obtain ⟨⟨⟨hLive, hSame⟩, hKey⟩, rfl⟩ := found
    exact ⟨hLive, hSame, hKey⟩

/-- With collision-free abstract names, a hit agrees with the source byte-for-byte. -/
theorem hit_equals_source [DecidableEq Key] (name : Bytes → Key)
    (unique : ∀ {a b}, name a = name b → a = b)
    {live same : Bool} {key : Key} {row : Option Bytes} {bytes original : Bytes}
    (found : hit name live same key row = some bytes) (originalName : name original = key) :
    bytes = original :=
  unique ((hit_checks_name name found).2.2.trans originalName.symm)

/-- A key is retained if it is a root or the target of a retained edge. -/
inductive Reachable (root : Key → Prop) (link : Key → Key → Prop) : Key → Prop
  | root {k} : root k → Reachable root link k
  | step {p k} : Reachable root link p → link p k → Reachable root link k

/-- Check that the copy contains the exact original bytes at each walked key. -/
def verified [DecidableEq Bytes] (walk : List Key) (source candidate : Key → Option Bytes) : Bool :=
  walk.all fun k => match source k, candidate k with
    | some before, some after => decide (before = after)
    | _, _ => false

/-- A partial or invalid copy is not published. -/
def publish [DecidableEq Bytes] (complete : Bool) (walk : List Key)
    (source candidate : Key → Option Bytes) : Option (Key → Option Bytes) :=
  if complete && verified walk source candidate then some candidate else none

/-- Every reachable source block survives successful publication with identical bytes. -/
theorem publish_preserves_reachable [DecidableEq Bytes] {root : Key → Prop}
    {link : Key → Key → Prop} {walk : List Key} {source candidate output : Key → Option Bytes}
    {complete : Bool} {key : Key} {bytes : Bytes}
    (covers : ∀ k, Reachable root link k → k ∈ walk)
    (found : publish complete walk source candidate = some output)
    (reached : Reachable root link key) (before : source key = some bytes) :
    output key = some bytes := by
  unfold publish at found
  split at found
  next accept =>
    simp only [Option.some.injEq] at found
    subst output
    have verifiedAll : verified walk source candidate = true := by
      simp at accept
      exact accept.2
    have checked := List.all_eq_true.mp verifiedAll key (covers key reached)
    cases h : candidate key <;> simp_all
  next => simp at found

/-- Keep each inventoried identity and length not covered by the walk, if known. -/
def omissions [DecidableEq Key] (walk : List Key)
    (inventory : Option (List (Key × Nat))) : Option (List (Key × Nat)) :=
  inventory.map (List.filter fun row => decide (row.1 ∉ walk))

/-- No inventory yields unknown rather than a known empty list. -/
theorem omissions_unknown [DecidableEq Key] (walk : List Key) :
    omissions walk none = none := rfl

/-- A known report contains exactly source entries outside the walked identities. -/
theorem omissions_exact [DecidableEq Key] (walk : List Key) (inventory : List (Key × Nat))
    (row : Key × Nat) :
    row ∈ (omissions walk (some inventory)).getD [] ↔ row ∈ inventory ∧ row.1 ∉ walk := by
  simp [omissions]

/-- If the archive writes only walked identities, none of the reported objects was copied. -/
theorem omissions_not_copied [DecidableEq Key] {walk : List Key} {inventory : List (Key × Nat)}
    {row : Key × Nat} {copied : Key → Prop} (onlyWalked : ∀ k, copied k → k ∈ walk)
    (reported : row ∈ (omissions walk (some inventory)).getD []) : ¬ copied row.1 :=
  fun h => ((omissions_exact walk inventory row).mp reported).2 (onlyWalked _ h)

/-- Cases for disk lookup and all-or-nothing separate publication. -/
def document (_ : Nat) : ModelCheck.Json :=
  let sample := "A"
  let cacheCases := [("good", true, true, some sample), ("wrong", true, true, some "B"),
    ("absent", true, true, none), ("revoked", false, true, some sample),
    ("other-partition", true, false, some sample)]
  let source := fun k : Nat => if k == 0 then some "root" else some sample
  let copyCases := [("all", true, some sample), ("missing", true, none),
    ("different", true, some "B"), ("interrupted", false, some sample)]
  let inventoryCases := [("orphan", some [(0, 8096), (1, 28)]),
    ("zero", some [(0, 8096)]), ("unknown", none)]
  .obj [("cache", .arr (cacheCases.map fun (label, live, same, row) =>
          .obj [("case", .str label), ("hit", .bool (hit id live same sample row).isSome)])),
        ("archive", .arr (copyCases.map fun (label, complete, child) =>
          let candidate := fun k : Nat => if k == 0 then some "root" else child
          .obj [("case", .str label),
            ("published", .bool (publish complete [0, 1] source candidate).isSome)])),
        ("inventory", .arr (inventoryCases.map fun (label, inventory) =>
          let result := omissions [0] inventory
          .obj [("case", .str label),
            ("source", (inventory.map fun rows => .arr (rows.map fun row => .num row.1)).getD .null),
            ("unreachable", (result.map fun rows =>
              .obj [("keys", .arr (rows.map fun row => .num row.1)),
                ("bytes", .num (rows.map Prod.snd).sum)]).getD .null)]))]

end CacheCompaction
