import OciLayers

/-!
# Recipe and OCI layer convergence

A recipe step (a Dockerfile instruction, say) changes a filesystem with a
sequence of deterministic operations. There are two ways to obtain the
result:

- apply the operations directly to the filesystem, as
  `covalence_cas_oci::Projection::apply_changes` does;
- write them as OCI layer members and apply those layers with the importer
  of `OciLayers`, as a client pulling the built image does.

`converge` proves both give the same filesystem. The materialization groups
the operations into layers: a layer starts at a whiteout or opaque marker, or
after one, and then takes entries. A whiteout acts on the layers below it
only, so a removal after an entry of the same layer must start a new layer.
A metadata change is written as the whole entry with its new metadata, as an
image builder's snapshot would.

Operations name non-root paths, except `clear`, which may clear the root.
Every name must be a `plainName`: a `validName` (not empty, `.` or `..`, and
without `/` or NUL) that does not start with `.wh.`. The Rust `Change` checks
the same through `covalence_cas_vfs::Path` and its own whiteout check.
-/

namespace OciRecipe

open OciLayers

/-- A deterministic filesystem operation. -/
inductive Op where
  /-- Create or overwrite a regular file. -/
  | write (p : Path) (data : String) (m : Meta)
  /-- Create a directory, or replace a directory's metadata. -/
  | mkdir (p : Path) (m : Meta)
  /-- Create or overwrite a symlink. -/
  | symlink (p : Path) (target : String) (m : Meta)
  /-- Delete a path and everything below it. -/
  | delete (p : Path)
  /-- Delete everything below a directory, keeping it. -/
  | clear (d : Path)
  /-- Set an existing entry's metadata, such as clamping its time. -/
  | setMeta (p : Path) (m : Meta)
  deriving DecidableEq, Repr

/-- A name a recipe may use: valid, and not a whiteout. -/
def plainName (n : String) : Bool := validName n && !hasWh n

/-- Every name is a `plainName`, and only `clear` may name the root. -/
def Op.valid : Op → Bool
  | .write p _ _ | .mkdir p _ | .symlink p _ _ | .delete p | .setMeta p _ =>
    !p.isEmpty && p.all plainName
  | .clear d => d.all plainName

def _root_.OciLayers.Node.withMeta : Node → Meta → Node
  | .dir _, m => .dir m
  | .file d _, m => .file d m
  | .link t _, m => .link t { m with mode := 511 }

/-- Put an entry, creating missing parents. -/
def put (p : Path) (n : Node) (s : State) : Except Err State :=
  match ensureParents p s with
  | .error e => .error e
  | .ok s => .ok (insert p n s)

/-- Apply one operation directly. -/
def run1 (s : State) : Op → Except Err State
  | .write p d m => put p (.file d m) s
  | .mkdir p m => put p (.dir m) s
  | .symlink p t m => put p (.link t { m with mode := 511 }) s
  | .delete p => ensureParents p (remove p s)
  | .clear d => ensureDirs d (clear d s)
  | .setMeta p m => match s p with
    | none => .error .missing
    | some n => put p (n.withMeta m) s

/-- Apply operations directly, in order. -/
def run (s : State) : List Op → Except Err State
  | [] => .ok s
  | op :: ops => match run1 s op with
    | .error e => .error e
    | .ok s => run s ops

/-! ## Materialization -/

def entryPath (p : Path) : RawPath := ⟨false, p.map Comp.name⟩
def whiteoutPath (p : Path) : RawPath :=
  ⟨false, p.dropLast.map Comp.name ++ [Comp.whiteout (p.getLast?.getD "")]⟩
def opaquePath (d : Path) : RawPath := ⟨false, d.map Comp.name ++ [Comp.opq]⟩

/-- Metadata written on whiteout and opaque markers; the importer ignores it. -/
def markerMeta : Meta := ⟨0, 0, 420, 0⟩

def _root_.OciLayers.Node.member : Node → Kind × Meta
  | .dir m => (.dir, m)
  | .file d m => (.file d, m)
  | .link t m => (.symlink t, m)

/-- The archive member for an operation, given the state just before it. -/
def member (s : State) : Op → Except Err Member
  | .write p d m => .ok ⟨entryPath p, .file d, m⟩
  | .mkdir p m => .ok ⟨entryPath p, .dir, m⟩
  | .symlink p t m => .ok ⟨entryPath p, .symlink t, m⟩
  | .delete p => .ok ⟨whiteoutPath p, .file "", markerMeta⟩
  | .clear d => .ok ⟨opaquePath d, .file "", markerMeta⟩
  | .setMeta p m => match s p with
    | none => .error .missing
    | some n => .ok ⟨entryPath p, ((n.withMeta m).member).1, ((n.withMeta m).member).2⟩

def isEntryMember (m : Member) : Bool :=
  match parse m with
  | .ok (.entry _) => true
  | _ => false

/-- Prepend a member to the first layer when that layer holds only entries;
otherwise start a new layer. -/
def attach (m : Member) : List (List Member) → List (List Member)
  | [] => [[m]]
  | l :: ls => if l.all isEntryMember then (m :: l) :: ls else [m] :: l :: ls

/-- The layers that reproduce the operations, base first. -/
def compile (s : State) : List Op → Except Err (List (List Member))
  | [] => .ok []
  | op :: ops => match member s op with
    | .error e => .error e
    | .ok m => match run1 s op with
      | .error e => .error e
      | .ok s' => match compile s' ops with
        | .error e => .error e
        | .ok ls => .ok (attach m ls)

/-- Layers whose DiffIDs match, as a builder writes them. -/
def layers (ls : List (List Member)) : List Layer := ls.map fun ms => ⟨ms, true⟩

/-! ## Proof -/

theorem plain_canon {n : String} (h : plainName n = true) : (Comp.name n).canon = .name n := by
  simp only [plainName, validName, Bool.and_eq_true, Bool.not_eq_true', bne_iff_ne, ne_eq] at h
  obtain ⟨⟨⟨⟨⟨h1, h2⟩, h3⟩, -⟩, -⟩, h6⟩ := h
  have h4 : n ≠ ".wh..wh..opq" := by intro e; subst e; simp [hasWh] at h6
  simp [Comp.canon, h1, h2, h3, h4, h6]

theorem plain_valid {n : String} (h : plainName n = true) : validName n = true := by
  simp only [plainName, Bool.and_eq_true] at h
  exact h.1

theorem normalize_names (q : Path) (last : Comp) (hq : q.all plainName = true)
    (hl : last.skip = false) (hd : last.isDotdot = false) (hc : last.canon = last)
    (hv : match last with
      | .whiteout x => plainName x = true
      | .opq => True
      | c => validName c.asName = true) :
    normalize ⟨false, q.map Comp.name ++ [last]⟩ =
      match last with
      | .whiteout x => .ok (.whiteout (q ++ [x]))
      | .opq => .ok (.opq q)
      | _ => .ok (.entry (q ++ [last.asName])) := by
  have hq' : ∀ n ∈ q, plainName n = true := fun n hn => List.all_eq_true.1 hq n hn
  have hcq : (q.map Comp.name).map Comp.canon = q.map Comp.name := by
    rw [List.map_map]
    exact List.map_congr_left fun n hn => plain_canon (hq' n hn)
  have hcs : (q.map Comp.name ++ [last]).map Comp.canon = q.map Comp.name ++ [last] := by
    simp only [List.map_append, hcq, List.map_cons, hc, List.map_nil]
  have hf : (q.map Comp.name ++ [last]).filter (fun c => !c.skip) = q.map Comp.name ++ [last] := by
    rw [List.filter_eq_self]
    intro c hc
    simp only [List.mem_append, List.mem_map, List.mem_singleton] at hc
    rcases hc with ⟨_, _, rfl⟩ | rfl
    · rfl
    · simp [hl]
  have ha : (q.map Comp.name ++ [last]).any Comp.isDotdot = false := by
    simp only [List.any_eq_false, List.mem_append, List.mem_map, List.mem_singleton]
    intro c hc
    rcases hc with ⟨_, _, rfl⟩ | rfl
    · simp [Comp.isDotdot]
    · simp [hd]
  have hmap : (q.map Comp.name).map Comp.asName = q := by
    rw [List.map_map]
    exact List.map_id'' (fun _ => rfl) q
  have hvq : q.all validName = true := List.all_eq_true.2 fun n hn => plain_valid (hq' n hn)
  have hroot : (RawPath.rooted ⟨false, q.map Comp.name ++ [last]⟩) = false := by
    cases q with
    | nil => cases last <;> simp_all [RawPath.rooted, Comp.skip]
    | cons n q =>
      have := plain_canon (hq' n List.mem_cons_self)
      simp [RawPath.rooted, this]
  simp only [normalize, hroot, hcs, hf, ha, hmap, hvq, List.getLast?_concat,
    List.dropLast_concat, Bool.false_eq_true, Bool.not_true, ite_false]
  cases last with
  | whiteout x =>
    simp only [plainName] at hv
    simp [hv]
  | opq => rfl
  | name n => simp_all
  | dot => simp [Comp.skip] at hl
  | dotdot => simp [Comp.isDotdot] at hd
  | empty => simp [Comp.skip] at hl

theorem eq_concat {p : Path} (h : p.isEmpty = false) : ∃ q x, p = q ++ [x] := by
  have hne : p ≠ [] := by intro e; subst e; simp at h
  exact ⟨p.dropLast, p.getLast hne, (List.dropLast_concat_getLast hne).symm⟩

theorem plain_split {q : Path} {x : String} (h : (q ++ [x]).all plainName = true) :
    q.all plainName = true ∧ plainName x = true := by
  simpa using h

theorem normalize_entry {p : Path} (h : p.isEmpty = false) (hp : p.all plainName = true) :
    normalize (entryPath p) = .ok (.entry p) := by
  obtain ⟨q, x, rfl⟩ := eq_concat h
  obtain ⟨hq, hx⟩ := plain_split hp
  simp only [entryPath, List.map_append, List.map_cons, List.map_nil]
  rw [normalize_names q (.name x) hq rfl rfl (plain_canon hx) (plain_valid hx)]
  rfl

theorem normalize_whiteout {p : Path} (h : p.isEmpty = false) (hp : p.all plainName = true) :
    normalize (whiteoutPath p) = .ok (.whiteout p) := by
  obtain ⟨q, x, rfl⟩ := eq_concat h
  obtain ⟨hq, hx⟩ := plain_split hp
  have hc : (Comp.whiteout x).canon = .whiteout x := by
    have : x ≠ ".wh..opq" := by intro e; subst e; simp [plainName, hasWh] at hx
    simp [Comp.canon, this]
  simp only [whiteoutPath, List.dropLast_concat, List.getLast?_concat, Option.getD_some]
  rw [normalize_names q (.whiteout x) hq rfl rfl hc hx]

theorem normalize_opaque {d : Path} (hd : d.all plainName = true) :
    normalize (opaquePath d) = .ok (.opq d) := by
  simp only [opaquePath]
  rw [normalize_names d .opq hd rfl rfl rfl trivial]

/-- The target each operation's member names. -/
def opTarget : Op → Target
  | .write p _ _ | .mkdir p _ | .symlink p _ _ | .setMeta p _ => .entry p
  | .delete p => .whiteout p
  | .clear d => .opq d

theorem member_parse {s : State} {op : Op} {m : Member} (hv : op.valid = true)
    (hm : member s op = .ok m) : parse m = .ok (opTarget op) := by
  cases op with
  | write p d a =>
    cases hm
    simp only [Op.valid, Bool.and_eq_true, Bool.not_eq_true'] at hv
    simp [parse, normalize_entry hv.1 hv.2, opTarget]
  | mkdir p a =>
    cases hm
    simp only [Op.valid, Bool.and_eq_true, Bool.not_eq_true'] at hv
    simp [parse, normalize_entry hv.1 hv.2, opTarget]
  | symlink p t a =>
    cases hm
    simp only [Op.valid, Bool.and_eq_true, Bool.not_eq_true'] at hv
    simp [parse, normalize_entry hv.1 hv.2, opTarget]
  | delete p =>
    cases hm
    simp only [Op.valid, Bool.and_eq_true, Bool.not_eq_true'] at hv
    simp [parse, normalize_whiteout hv.1 hv.2, opTarget]
  | clear d =>
    cases hm
    simp only [Op.valid] at hv
    simp [parse, normalize_opaque hv, opTarget]
  | setMeta p a =>
    simp only [Op.valid, Bool.and_eq_true, Bool.not_eq_true'] at hv
    simp only [member] at hm
    split at hm
    · cases hm
    · cases hm
      simp [parse, normalize_entry hv.1 hv.2, opTarget]

theorem node_member (n : Node) (m : Meta) :
    node (n.withMeta m).member.1 (n.withMeta m).member.2 = some (n.withMeta m) := by
  cases n <;> rfl

theorem applyMembers_single {s : State} {m : Member} {t : Target} (hp : parse m = .ok t) :
    applyMembers s [m] = upper (lower s t) m t := by
  simp only [applyMembers, parseAll, hp, lowerAll, upperAll]
  cases upper (lower s t) m t <;> rfl

/-- One operation's member, applied as a layer, is the operation. -/
theorem single {s : State} {op : Op} {m : Member} (hv : op.valid = true)
    (hm : member s op = .ok m) : applyMembers s [m] = run1 s op := by
  rw [applyMembers_single (member_parse hv hm)]
  cases op with
  | write p d a => cases hm; rfl
  | mkdir p a => cases hm; rfl
  | symlink p t a => cases hm; rfl
  | delete p => cases hm; rfl
  | clear d => cases hm; rfl
  | setMeta p a =>
    simp only [member] at hm
    split at hm
    · cases hm
    · rename_i n hn
      cases hm
      simp only [opTarget, lower, upper, run1, hn, put]
      cases ensureParents p s with
      | error e => rfl
      | ok s => simp only [node_member]

theorem entries_parse {l : List Member} (h : l.all isEntryMember = true) :
    ∃ ts, parseAll l = .ok ts ∧ ∀ y ∈ ts, ∃ p, y.2 = .entry p := by
  induction l with
  | nil => exact ⟨[], rfl, fun _ h => by cases h⟩
  | cons x l ih =>
    simp only [List.all_cons, Bool.and_eq_true] at h
    obtain ⟨ts, hts, hall⟩ := ih h.2
    have hx := h.1
    unfold isEntryMember at hx
    split at hx
    · rename_i p hp
      refine ⟨(x, .entry p) :: ts, by simp [parseAll, hp, hts], ?_⟩
      intro y hy
      cases hy with
      | head => exact ⟨p, rfl⟩
      | tail _ hy => exact hall y hy
    · cases hx

theorem lowerAll_entries {s : State} {ts : List (Member × Target)}
    (h : ∀ y ∈ ts, ∃ p, y.2 = .entry p) : lowerAll s ts = s := by
  induction ts with
  | nil => rfl
  | cons y ts ih =>
    obtain ⟨m, t⟩ := y
    obtain ⟨p, hp⟩ := h (m, t) List.mem_cons_self
    simp only at hp
    subst hp
    exact ih (fun y hy => h y (List.mem_cons_of_mem _ hy))

/-- A member followed by entries applies as that member's layer, then the
entries' layer: whiteouts at the head of a layer act first in both. -/
theorem applyMembers_cons {s : State} {m : Member} {t : Target} {l : List Member}
    (hp : parse m = .ok t) (hl : l.all isEntryMember = true) :
    applyMembers s (m :: l) =
      match applyMembers s [m] with
      | .error e => .error e
      | .ok s' => applyMembers s' l := by
  obtain ⟨ts, hts, hall⟩ := entries_parse hl
  rw [applyMembers_single hp]
  simp only [applyMembers, parseAll, hp, hts, lowerAll, upperAll]
  rw [lowerAll_entries hall]
  cases upper (lower s t) m t with
  | error e => rfl
  | ok s' => simp only [lowerAll_entries hall]

theorem attach_ne_nil (m : Member) (ls : List (List Member)) : attach m ls ≠ [] := by
  cases ls with
  | nil => simp [attach]
  | cons l ls =>
    simp only [attach]
    split <;> simp

theorem compile_nil {s : State} {ops : List Op} (h : compile s ops = .ok []) : ops = [] := by
  cases ops with
  | nil => rfl
  | cons op ops =>
    simp only [compile] at h
    split at h
    · cases h
    · split at h
      · cases h
      · split at h
        · cases h
        · simp only [Except.ok.injEq] at h
          exact absurd h (attach_ne_nil _ _)

/-- **Convergence.** Applying the operations directly and applying their
materialized layers with the OCI importer give the same filesystem. -/
theorem converge {s : State} {ops : List Op} {ls : List (List Member)}
    (hv : ops.all Op.valid = true) (h : compile s ops = .ok ls) :
    applyLayers s (layers ls) = run s ops := by
  induction ops generalizing s ls with
  | nil => cases h; rfl
  | cons op ops ih =>
    simp only [List.all_cons, Bool.and_eq_true] at hv
    simp only [compile] at h
    split at h
    · cases h
    · rename_i m hm
      split at h
      · cases h
      · rename_i s' hs'
        split at h
        · cases h
        · rename_i ls' hls'
          cases h
          have hrun : run s (op :: ops) = run s' ops := by simp only [run, hs']
          have hsingle : applyMembers s [m] = .ok s' := (single hv.1 hm).trans hs'
          rw [hrun, ← ih hv.2 hls']
          cases ls' with
          | nil =>
            cases compile_nil hls'
            simp [attach, layers, applyLayers, applyLayer, hsingle]
          | cons l rest =>
            by_cases hl : l.all isEntryMember = true
            · simp only [attach, hl, ite_true, layers, List.map_cons, applyLayers, applyLayer]
              rw [applyMembers_cons (member_parse hv.1 hm) hl, hsingle]
            · simp only [attach, hl, ite_false, Bool.false_eq_true, layers, List.map_cons,
                applyLayers, applyLayer, ite_true, hsingle]

/-- Materialization succeeds exactly when direct application does. -/
theorem compile_ok_iff {s : State} {ops : List Op} :
    (∃ ls, compile s ops = .ok ls) ↔ (∃ t, run s ops = .ok t) := by
  induction ops generalizing s with
  | nil => exact ⟨fun _ => ⟨s, rfl⟩, fun _ => ⟨[], rfl⟩⟩
  | cons op ops ih =>
    have hmember : ∀ s', run1 s op = .ok s' → ∃ m, member s op = .ok m := by
      intro s' hr
      cases op with
      | setMeta p a =>
        simp only [run1] at hr
        simp only [member]
        split
        · rename_i hn; rw [hn] at hr; cases hr
        · exact ⟨_, rfl⟩
      | _ => exact ⟨_, rfl⟩
    constructor
    · rintro ⟨ls, h⟩
      simp only [compile] at h
      split at h
      · cases h
      · split at h
        · cases h
        · rename_i s' hs'
          split at h
          · cases h
          · rename_i ls' hls'
            obtain ⟨t, ht⟩ := ih.1 ⟨ls', hls'⟩
            exact ⟨t, by simp only [run, hs', ht]⟩
    · rintro ⟨t, h⟩
      simp only [run] at h
      split at h
      · cases h
      · rename_i s' hs'
        obtain ⟨m, hm⟩ := hmember s' hs'
        obtain ⟨ls', hls'⟩ := ih.2 ⟨t, h⟩
        exact ⟨attach m ls', by simp only [compile, hm, hs', hls']⟩

/-! ## Vectors -/

open ModelCheck.Json

def opJson : Op → ModelCheck.Json
  | .write p d m => obj [("op", str "write"), ("path", str (pathText p)), ("data", str d),
      ("meta", metaJson m)]
  | .mkdir p m => obj [("op", str "mkdir"), ("path", str (pathText p)), ("meta", metaJson m)]
  | .symlink p t m => obj [("op", str "symlink"), ("path", str (pathText p)), ("target", str t),
      ("meta", metaJson m)]
  | .delete p => obj [("op", str "delete"), ("path", str (pathText p))]
  | .clear d => obj [("op", str "clear"), ("path", str (pathText d))]
  | .setMeta p m => obj [("op", str "set-meta"), ("path", str (pathText p)), ("meta", metaJson m)]

def opPaths : Op → List Path
  | .write p _ _ | .mkdir p _ | .symlink p _ _ | .delete p | .clear p | .setMeta p _ => [p]

structure Case where
  name : String
  base : List Op
  step : List Op

def caseJson (c : Case) : ModelCheck.Json :=
  let ps := (c.base ++ c.step).flatMap opPaths
  match run State.empty c.base with
  | .error _ => obj [("name", str c.name), ("error", str "invalid base")]
  | .ok s =>
    obj [("name", str c.name), ("base", arr (c.base.map opJson)), ("ops", arr (c.step.map opJson)),
      ("layers", match compile s c.step with
        | .ok ls => arr (ls.map fun l => arr (l.map memberJson))
        | .error _ => .null),
      ("expect", resultJson (run s c.step) ps)]

def a0 : Meta := ⟨0, 0, 420, 1700000000⟩
def ax : Meta := ⟨0, 0, 493, 1700000000⟩
def au : Meta := ⟨1000, 1000, 384, 1700000002⟩
/-- `SOURCE_DATE_EPOCH`-style canonical metadata. -/
def canon : Meta := ⟨0, 0, 420, 0⟩
def canonDir : Meta := ⟨0, 0, 493, 0⟩

def baseOps : List Op := [.mkdir ["etc"] ax, .write ["etc", "os-release"] "debian" a0,
  .mkdir ["usr"] ax, .mkdir ["usr", "bin"] ax, .write ["usr", "bin", "sh"] "dash" ax,
  .symlink ["bin"] "usr/bin" a0, .mkdir ["var"] ax, .mkdir ["var", "cache"] ax,
  .write ["var", "cache", "a"] "1" a0, .write ["var", "cache", "b"] "2" a0]

def cases : List Case := [
  ⟨"create-files-and-directories", baseOps,
    [.mkdir ["opt"] ax, .write ["opt", "app"] "v1" ax, .write ["opt", "lib", "x.so"] "elf" a0]⟩,
  ⟨"overwrite-then-delete-in-one-step", baseOps,
    [.write ["etc", "hosts"] "h" a0, .delete ["etc", "hosts"]]⟩,
  ⟨"delete-then-recreate", baseOps,
    [.delete ["var", "cache"], .mkdir ["var", "cache"] au, .write ["var", "cache", "c"] "3" a0]⟩,
  ⟨"clear-directory", baseOps, [.clear ["var", "cache"], .write ["var", "cache", "c"] "3" a0]⟩,
  ⟨"entry-then-clear-same-directory", baseOps,
    [.write ["var", "cache", "c"] "3" a0, .clear ["var", "cache"]]⟩,
  ⟨"clear-root", baseOps, [.clear [], .write ["only"] "o" a0]⟩,
  ⟨"replace-directory-with-file", baseOps, [.write ["var"] "flat" a0]⟩,
  ⟨"replace-file-with-directory", baseOps,
    [.mkdir ["etc", "os-release"] ax, .write ["etc", "os-release", "id"] "x" a0]⟩,
  ⟨"canonicalize-metadata", baseOps,
    [.write ["etc", "build"] "b" au, .setMeta ["etc", "build"] canon, .setMeta ["etc"] canonDir,
     .setMeta ["bin"] canon, .setMeta ["var", "cache", "a"] canon]⟩,
  ⟨"directory-metadata-keeps-children", baseOps, [.mkdir ["usr"] au]⟩,
  ⟨"delete-missing-creates-parents", baseOps, [.delete ["srv", "www", "old"]]⟩,
  ⟨"many-whiteouts-make-many-layers", baseOps,
    [.delete ["etc", "os-release"], .delete ["usr", "bin", "sh"], .write ["usr", "bin", "sh"] "busybox" ax,
     .delete ["var"], .write ["var", "log"] "" a0]⟩,
  ⟨"from-empty", [], [.write ["a", "b", "c"] "deep" a0, .symlink ["a", "l"] "b/c" a0, .clear ["a"]]⟩,
  ⟨"write-below-file-fails", baseOps, [.write ["etc", "os-release", "x"] "x" a0]⟩,
  ⟨"write-below-symlink-fails", baseOps, [.write ["bin", "ls"] "x" a0]⟩,
  ⟨"set-meta-of-missing-fails", baseOps, [.setMeta ["nope"] canon]⟩
]

def document (_ : Nat) : ModelCheck.Json :=
  obj [("schema", num 1), ("model", str "OciRecipe"), ("marker_meta", metaJson markerMeta),
    ("cases", arr (cases.map caseJson))]

end OciRecipe
