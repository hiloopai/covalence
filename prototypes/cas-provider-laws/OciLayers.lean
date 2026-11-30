import ModelCheck

/-!
# OCI v1 layer application and the whiteout algebra

How `covalence_cas_oci::Projection` applies an image's ordered layers to a
filesystem, without extracting anything to the host.

- A tar member's path is split on `/`. An empty or absolute path is
  rejected. Empty and `.` components are dropped; a `..` component is
  rejected. Every remaining name must be valid (not empty, `.` or `..`, and
  without `/` or NUL), whatever the model constructor spelling it: the
  importer sees only bytes. What remains is the member's path below the image
  root.
- A last component `.wh.<name>` is a whiteout: it removes `<name>` and
  everything below it. `<name>` must be valid and must not start with `.wh.`. `.wh..wh..opq` is an opaque marker: it removes every
  child of its directory. Both must be empty regular files.
- A layer applies in two passes, as the Rust importer does. The first
  applies every whiteout and opaque marker to the lower layers. The second
  applies the members in archive order: it creates missing parent
  directories (owner 0, mode 0755, time 0) and refuses a parent that is not a
  directory; it then puts the entry. So whiteouts never remove an entry of
  their own layer.
- Putting a directory over a directory replaces its metadata and keeps its
  children. Any other put removes what was at the path, children included.
- Character and block devices and FIFOs are rejected. Symlink modes read as
  0777. A root member must be a directory and changes nothing.
- A layer is applied only when its uncompressed bytes match its DiffID; layers
  apply base first. ChainIDs fold DiffIDs with a hash.

The model leaves out hardlinks, extended attributes, PAX records and the
path length limits, which `crates/cas/oci/tests` cover. States are total
functions from paths to entries; the root is a directory and is not stored.
-/

namespace OciLayers

/-- Owner, mode and modification time. -/
structure Meta where
  uid : Nat
  gid : Nat
  mode : Nat
  mtime : Nat
  deriving DecidableEq, Repr

/-- Metadata of a directory the importer creates: root-owned, 0755, epoch. -/
def implicitMeta : Meta := ⟨0, 0, 493, 0⟩

/-- A filesystem entry. -/
inductive Node where
  | dir (m : Meta)
  | file (data : String) (m : Meta)
  | link (target : String) (m : Meta)
  deriving DecidableEq, Repr

def Node.isDir : Node → Bool
  | .dir _ => true
  | _ => false

/-- A path below the root, as names. The root is `[]`. -/
abbrev Path := List String

/-- A filesystem: the entry at each path below the root, if any. -/
abbrev State := Path → Option Node

/-- The empty image: only the root directory. -/
def State.empty : State := fun _ => none

/-- `p` is `q` or one of its ancestors. -/
def pre : Path → Path → Bool
  | [], _ => true
  | _ :: _, [] => false
  | a :: p, b :: q => a == b && pre p q

theorem pre_refl (p : Path) : pre p p = true := by
  induction p with
  | nil => rfl
  | cons a p ih => simp [pre, ih]

/-- Set the entry at `p`. -/
def set (s : State) (p : Path) (n : Node) : State := fun q => if q = p then some n else s q

/-- Remove `p` and everything below it: a whiteout. -/
def remove (p : Path) (s : State) : State := fun q => if pre p q then none else s q

/-- Remove everything below `d`, keeping `d`: an opaque marker. -/
def clear (d : Path) (s : State) : State := fun q => if pre d q && q != d then none else s q

/-- Whiteouts of one layer commute: their order in the archive does not matter. -/
theorem remove_comm (p q : Path) (s : State) : remove p (remove q s) = remove q (remove p s) := by
  funext r
  simp only [remove]
  by_cases hp : pre p r <;> by_cases hq : pre q r <;> simp [hp, hq]

theorem clear_comm (d e : Path) (s : State) : clear d (clear e s) = clear e (clear d s) := by
  funext r
  simp only [clear]
  by_cases hd : (pre d r && r != d) <;> by_cases he : (pre e r && r != e) <;> simp [hd, he]

/-- Whiting out a directory also clears it. -/
theorem remove_clear (p : Path) (s : State) : remove p (clear p s) = remove p s := by
  funext r
  simp only [remove, clear]
  by_cases hp : pre p r <;> simp [hp]

/-- Why a layer was refused. -/
inductive Err where
  /-- An unsafe path, a malformed whiteout, a non-directory parent or root member. -/
  | archive
  /-- A device node or FIFO. -/
  | unsupported
  /-- The uncompressed layer does not match its DiffID. -/
  | diffId
  /-- A recipe changes the metadata of a path that does not exist. -/
  | missing
  deriving DecidableEq, Repr

/-- The one-step directory check for `a`: create it if missing. -/
def ensure1 (s : State) (a : Path) : Except Err State :=
  match s a with
  | none => .ok (set s a (.dir implicitMeta))
  | some (.dir _) => .ok s
  | some _ => .error .archive

/-- The non-root prefixes of `p`, shortest first, `p` included. -/
def prefixes (p : Path) : List Path := (List.range p.length).map fun i => p.take (i + 1)

/-- Make `d` and its ancestors directories, creating the missing ones. -/
def ensureDirs (d : Path) (s : State) : Except Err State := (prefixes d).foldlM ensure1 s

/-- Make the ancestors of `p` directories. -/
def ensureParents (p : Path) (s : State) : Except Err State := ensureDirs p.dropLast s

/-- Put `n` at `p`, its parents already directories. A directory over a
directory keeps the children. -/
def insert (p : Path) (n : Node) (s : State) : State :=
  if n.isDir && (s p).any Node.isDir then set s p n else set (remove p s) p n

/-- `ensure1` never removes or changes an entry. -/
theorem ensure1_keeps {s s' : State} {a q : Path} (h : ensure1 s a = .ok s')
    (hq : s q ≠ none) : s' q = s q := by
  unfold ensure1 at h
  split at h
  · rename_i hn
    cases h
    simp only [set]
    split
    · subst_vars; exact absurd hn hq
    · rfl
  · cases h; rfl
  · cases h

theorem foldlM_ensure1_keeps (as : List Path) :
    ∀ {s s' : State} {q : Path}, as.foldlM ensure1 s = .ok s' → s q ≠ none → s' q = s q := by
  induction as with
  | nil => intro s s' q h _; cases h; rfl
  | cons a as ih =>
    intro s s' q h hq
    simp only [List.foldlM_cons] at h
    cases h1 : ensure1 s a with
    | error e => rw [h1] at h; cases h
    | ok s1 =>
      rw [h1] at h
      have k1 := ensure1_keeps h1 hq
      have : s1 q ≠ none := by rw [k1]; exact hq
      rw [ih h this, k1]

/-- Creating parents never removes or changes an existing entry. Hence a
whiteout or opaque marker, which only creates parents in the second pass,
never removes an entry its own layer put. -/
theorem ensureDirs_keeps {d q : Path} {s s' : State} (h : ensureDirs d s = .ok s')
    (hq : s q ≠ none) : s' q = s q :=
  foldlM_ensure1_keeps _ h hq

/-! ## Archive members -/

/-- A name the importer accepts as a path component, as
`covalence_cas_vfs::is_name` checks it without its 255-byte limit: not empty,
`.` or `..`, and without `/` or NUL. -/
def validName (n : String) : Bool :=
  n != "" && n != "." && n != ".." && !n.contains '/' && !n.contains '\x00'

/-- Whether a name starts with `.wh.`, which marks a whiteout. -/
def hasWh (n : String) : Bool := n.startsWith ".wh."

/-- A path component as the archive spells it. `whiteout n` is `.wh.<n>`;
`opq` is `.wh..wh..opq`; `empty` comes from `//`, a leading or a trailing
`/`. -/
inductive Comp where
  | name (n : String)
  | whiteout (n : String)
  | opq
  | dot
  | dotdot
  | empty
  deriving DecidableEq, Repr

/-- The component as a name, when it is not last. -/
def Comp.asName : Comp → String
  | .name n => n
  | .whiteout n => ".wh." ++ n
  | .opq => ".wh..wh..opq"
  | .dot => "."
  | .dotdot => ".."
  | .empty => ""

/-- The component's bytes in the archive. -/
def Comp.text (c : Comp) : String := c.asName

/-- How the importer reads the component's bytes, `c.text`: by its bytes, not
by the constructor that spelled them.

- A `name` spelled `""`, `.` or `..` is `empty`, `dot` or `dotdot`; one
  spelled `.wh..wh..opq` is the opaque marker; one spelled `.wh.<x>` is a
  whiteout of `x`.
- A whiteout of `.wh..opq` is the opaque marker.

So `[.name ".."]` and `[.dotdot]`, which render as the same bytes, normalize
alike. A component holding `/` is left as it is; its name is not valid. -/
def Comp.canon : Comp → Comp
  | .name n =>
    if n = "" then .empty else if n = "." then .dot else if n = ".." then .dotdot
    else if n = ".wh..wh..opq" then .opq
    else if hasWh n then .whiteout (n.drop 4).copy
    else .name n
  | .whiteout x => if x = ".wh..opq" then .opq else .whiteout x
  | c => c

/-- A member path: a leading `/` and the components between slashes. -/
structure RawPath where
  absolute : Bool
  comps : List Comp
  deriving DecidableEq, Repr

def RawPath.text (r : RawPath) : String :=
  (if r.absolute then "/" else "") ++ "/".intercalate (r.comps.map Comp.text)

/-- Whether the path's bytes are empty or start with `/`, both of which the
importer refuses: it is absolute, has no components, or its first component
is empty. -/
def RawPath.rooted (r : RawPath) : Bool :=
  r.absolute || r.comps.head?.all (·.canon == .empty)

/-- Dropped while normalizing. -/
def Comp.skip : Comp → Bool
  | .dot | .empty => true
  | _ => false

def Comp.isDotdot : Comp → Bool
  | .dotdot => true
  | _ => false

/-- What a normalized member path names. -/
inductive Target where
  | root
  | entry (p : Path)
  | whiteout (p : Path)
  | opq (d : Path)
  deriving DecidableEq, Repr

/-- Normalize a member path, as the Rust importer does with its bytes.

- Refuse an empty or absolute path.
- Read each component by its bytes (`Comp.canon`). Drop `.` and empty
  components; refuse `..`.
- Refuse any remaining component whose name is not a `validName`.
- A last `.wh.<x>` is a whiteout of `x`; `x` must be a `validName` that does
  not itself start with `.wh.`. A last `.wh..wh..opq` is an opaque marker. -/
def normalize (r : RawPath) : Except Err Target :=
  if r.rooted then .error .archive else
  let cs := (r.comps.map Comp.canon).filter (fun c => !c.skip)
  if cs.any Comp.isDotdot then .error .archive else
  if !(cs.dropLast.map Comp.asName).all validName then .error .archive else
  match cs.getLast? with
  | none => .ok .root
  | some (.whiteout x) =>
    if validName x && !hasWh x then .ok (.whiteout (cs.dropLast.map Comp.asName ++ [x]))
    else .error .archive
  | some .opq => .ok (.opq (cs.dropLast.map Comp.asName))
  | some c => if validName c.asName then .ok (.entry (cs.map Comp.asName)) else .error .archive

theorem normalize_absolute (cs : List Comp) : normalize ⟨true, cs⟩ = .error .archive := by
  simp [normalize, RawPath.rooted]

/-- A component that reads as `..` is rejected anywhere, even when the path
would stay inside, however it is spelled. -/
theorem normalize_dotdot (cs : List Comp) (c : Comp) (hc : c.canon = .dotdot) (h : c ∈ cs) :
    normalize ⟨false, cs⟩ = .error .archive := by
  have : ((cs.map Comp.canon).filter (fun c => !c.skip)).any Comp.isDotdot = true :=
    List.any_eq_true.2 ⟨.dotdot, List.mem_filter.2 ⟨List.mem_map.2 ⟨c, h, hc⟩, rfl⟩, rfl⟩
  unfold normalize
  split
  · rfl
  · simp [this]

/-- `..` spelled as a name is `..`. -/
theorem canon_name_dotdot : (Comp.name "..").canon = .dotdot := by
  simp [Comp.canon]

theorem canon_dotdot : Comp.dotdot.canon = .dotdot := rfl

/-- A whiteout of `..`, `.`, the empty name, or a name with `/` or NUL is
refused, whatever precedes it. -/
theorem normalize_whiteout_invalid (q : List Comp) (x : String) (hx : validName x = false) :
    normalize ⟨false, q ++ [.whiteout x]⟩ = .error .archive := by
  have hopq : x ≠ ".wh..opq" := by intro e; subst e; simp [validName] at hx
  unfold normalize
  split
  · rfl
  · simp only [List.map_append, List.map_cons, List.map_nil, Comp.canon, hopq, ite_false,
      List.filter_append, List.filter_cons, Comp.skip, Bool.not_false, ite_true,
      List.filter_nil, List.getLast?_concat]
    split
    · rfl
    · split
      · rfl
      · simp [hx]

theorem dropLast_valid {cs : List Comp} {c : Comp} (hl : cs.getLast? = some c)
    (hd : (cs.dropLast.map Comp.asName).all validName = true) (hc : validName c.asName = true) :
    (cs.map Comp.asName).all validName = true := by
  have hne : cs ≠ [] := by intro e; subst e; simp at hl
  have hlast : cs.getLast hne = c := by
    rw [List.getLast?_eq_some_getLast hne] at hl; exact Option.some.inj hl
  rw [← List.dropLast_concat_getLast hne, hlast]
  simp only [List.map_append, List.map_cons, List.map_nil, List.all_append, hd, List.all_cons,
    hc, List.all_nil, Bool.and_self]

/-- A normalized path is safe to join below the root, judged by the names it
yields rather than by the constructors that spelled them: it was relative
and not empty, and every name is a `validName`, so none is empty, `.` or
`..` or holds a `/` or NUL. A whiteout's target also does not start with
`.wh.`. -/
theorem normalize_safe {r : RawPath} {t : Target} (h : normalize r = .ok t) :
    r.rooted = false ∧
      match t with
      | .root => True
      | .entry p => p ≠ [] ∧ ∀ n ∈ p, validName n = true
      | .whiteout p => (∀ n ∈ p, validName n = true) ∧ (p.getLast?.all fun x => !hasWh x)
      | .opq d => ∀ n ∈ d, validName n = true := by
  unfold normalize at h
  split at h
  · cases h
  · rename_i hr
    refine ⟨by simpa using hr, ?_⟩
    simp only at h
    split at h
    · cases h
    · split at h
      · cases h
      · rename_i hd
        simp only [Bool.not_eq_true', Bool.not_eq_false] at hd
        have hd' : ∀ n ∈ ((r.comps.map Comp.canon).filter (fun c => !c.skip)).dropLast.map
            Comp.asName, validName n = true := fun n hn => List.all_eq_true.1 hd n hn
        split at h
        · cases h; trivial
        · split at h
          · rename_i hx
            cases h
            simp only [Bool.and_eq_true, Bool.not_eq_true'] at hx
            refine ⟨fun n hn => ?_, by simp [hx.2]⟩
            simp only [List.mem_append, List.mem_singleton] at hn
            rcases hn with hn | rfl
            · exact hd' n hn
            · exact hx.1
          · cases h
        · cases h; exact hd'
        · rename_i c _ _ hl
          split at h
          · rename_i hc
            cases h
            have hne : (r.comps.map Comp.canon).filter (fun c => !c.skip) ≠ [] := by
              intro e; rw [e] at hl; cases hl
            refine ⟨by simpa using hne, ?_⟩
            exact List.all_eq_true.1 (dropLast_valid hl hd hc)
          · cases h

/-- Not empty, `.` or `..`: a name that cannot leave or alias its directory. -/
def SafeName (n : String) : Prop := n ≠ "" ∧ n ≠ "." ∧ n ≠ ".."

theorem validName_safe {n : String} (h : validName n = true) : SafeName n := by
  simp only [validName, Bool.and_eq_true, bne_iff_ne, ne_eq] at h
  exact ⟨h.1.1.1.1, h.1.1.1.2, h.1.1.2⟩

/-- The names a target names. -/
def Target.names : Target → Path
  | .root => []
  | .entry p | .whiteout p | .opq p => p

/-- Every name of a normalized path is safe: none is empty, `.` or `..`,
however the archive spelled it. This covers entries, whiteout targets and
opaque directories. -/
theorem normalize_names_safe {r : RawPath} {t : Target} (h : normalize r = .ok t) :
    r.absolute = false ∧ ∀ n ∈ t.names, SafeName n := by
  obtain ⟨hr, ht⟩ := normalize_safe h
  refine ⟨by simp only [RawPath.rooted, Bool.or_eq_false_iff] at hr; exact hr.1, ?_⟩
  intro n hn
  apply validName_safe
  cases t with
  | root => cases hn
  | entry p => exact ht.2 n hn
  | whiteout p => exact ht.1 n hn
  | opq d => exact ht n hn

/-- The component a text between slashes parses to, as the importer reads
it. The vectors check that every component reads as its own text does, so
the Rust replay, which sees only text, reads what the model reads. -/
def Comp.ofText (t : String) : Comp :=
  if t = "" then .empty
  else if t = "." then .dot
  else if t = ".." then .dotdot
  else if t = ".wh..wh..opq" then .opq
  else if t.toList.take 4 == ".wh.".toList then .whiteout (String.ofList (t.toList.drop 4))
  else .name t

/-- The component's text has no `/` and the model reads it as it reads that
text. -/
def Comp.readsAsText (c : Comp) : Bool :=
  !c.text.toList.contains '/' && (Comp.ofText c.text).canon == c.canon

/-- What a member is. Devices and FIFOs carry their tar type. -/
inductive Kind where
  | dir
  | file (data : String)
  | symlink (target : String)
  | device (type : String)
  deriving DecidableEq, Repr

/-- An archive member. -/
structure Member where
  path : RawPath
  kind : Kind
  attrs : Meta
  deriving DecidableEq, Repr

/-- The entry a non-device member puts. Symlinks read as mode 0777. -/
def node : Kind → Meta → Option Node
  | .dir, m => some (.dir m)
  | .file d, m => some (.file d m)
  | .symlink t, m => some (.link t { m with mode := 511 })
  | .device _, _ => none

/-- First pass, per member: the member's target. Whiteouts and opaque
markers must be empty regular files. -/
def parse (m : Member) : Except Err Target :=
  match normalize m.path with
  | .error e => .error e
  | .ok t =>
    match t with
    | .whiteout _ | .opq _ => if m.kind = .file "" then .ok t else .error .archive
    | _ => .ok t

def parseAll : List Member → Except Err (List (Member × Target))
  | [] => .ok []
  | m :: ms => match parse m with
    | .error e => .error e
    | .ok t => match parseAll ms with
      | .error e => .error e
      | .ok ts => .ok ((m, t) :: ts)

/-- First pass: whiteouts and opaque markers act on the lower layers. -/
def lower (s : State) : Target → State
  | .whiteout p => remove p s
  | .opq d => clear d s
  | _ => s

def lowerAll (s : State) : List (Member × Target) → State
  | [] => s
  | (_, t) :: ts => lowerAll (lower s t) ts

/-- Second pass, per member, in archive order. -/
def upper (s : State) (m : Member) : Target → Except Err State
  | .root => if m.kind = .dir then .ok s else .error .archive
  | .whiteout p => ensureParents p s
  | .opq d => ensureDirs d s
  | .entry p => match ensureParents p s with
    | .error e => .error e
    | .ok s => match node m.kind m.attrs with
      | none => .error .unsupported
      | some n => .ok (insert p n s)

def upperAll (s : State) : List (Member × Target) → Except Err State
  | [] => .ok s
  | (m, t) :: ts => match upper s m t with
    | .error e => .error e
    | .ok s => upperAll s ts

/-- Apply one layer's members. -/
def applyMembers (s : State) (ms : List Member) : Except Err State :=
  match parseAll ms with
  | .error e => .error e
  | .ok ts => upperAll (lowerAll s ts) ts

/-- A layer: its members and whether its uncompressed bytes match its DiffID. -/
structure Layer where
  members : List Member
  diffIdOk : Bool

/-- Apply a layer, checking the DiffID before any member. -/
def applyLayer (s : State) (l : Layer) : Except Err State :=
  if l.diffIdOk then applyMembers s l.members else .error .diffId

/-- Apply layers base first. -/
def applyLayers (s : State) : List Layer → Except Err State
  | [] => .ok s
  | l :: ls => match applyLayer s l with
    | .error e => .error e
    | .ok s => applyLayers s ls

/-- Layer order composes: the layers of a base image, then those of a child. -/
theorem applyLayers_append (s : State) (l₁ l₂ : List Layer) :
    applyLayers s (l₁ ++ l₂) =
      match applyLayers s l₁ with
      | .error e => .error e
      | .ok s => applyLayers s l₂ := by
  induction l₁ generalizing s with
  | nil => rfl
  | cons l ls ih =>
    simp only [List.cons_append, applyLayers]
    cases applyLayer s l with
    | error e => rfl
    | ok s => exact ih s

/-- No layer is applied unless it matches its DiffID. -/
theorem applyLayer_diffId {s s' : State} {l : Layer} (h : applyLayer s l = .ok s') :
    l.diffIdOk = true := by
  unfold applyLayer at h
  split at h
  · assumption
  · cases h

theorem upper_device {s s' : State} {m : Member} {t : Target} {ty : String}
    (hk : m.kind = .device ty) (ht : ∀ p, t ≠ .whiteout p) (ho : ∀ d, t ≠ .opq d)
    (h : upper s m t = .ok s') : False := by
  cases t with
  | root => simp [upper, hk] at h
  | whiteout p => exact ht p rfl
  | opq d => exact ho d rfl
  | entry p =>
    simp only [upper] at h
    split at h
    · cases h
    · simp [hk, node] at h

theorem parseAll_mem {ms : List Member} {ts : List (Member × Target)}
    (h : parseAll ms = .ok ts) : ∀ m ∈ ms, ∃ t, (m, t) ∈ ts ∧ parse m = .ok t := by
  induction ms generalizing ts with
  | nil => intro m hm; cases hm
  | cons m ms ih =>
    intro x hx
    simp only [parseAll] at h
    split at h
    · cases h
    · rename_i t ht
      split at h
      · cases h
      · rename_i ts' hts
        cases h
        cases hx with
        | head => exact ⟨t, List.mem_cons_self, ht⟩
        | tail _ hx =>
          obtain ⟨t', hm, hp⟩ := ih hts x hx
          exact ⟨t', List.mem_cons_of_mem _ hm, hp⟩

theorem upperAll_mem {s s' : State} {ts : List (Member × Target)}
    (h : upperAll s ts = .ok s') : ∀ x ∈ ts, ∃ s₀ s₁, upper s₀ x.1 x.2 = .ok s₁ := by
  induction ts generalizing s with
  | nil => intro x hx; cases hx
  | cons y ts ih =>
    intro x hx
    obtain ⟨m, t⟩ := y
    simp only [upperAll] at h
    split at h
    · cases h
    · rename_i s1 h1
      cases hx with
      | head => exact ⟨s, s1, h1⟩
      | tail _ hx => exact ih h x hx

/-- A layer with a device node or FIFO is never applied. -/
theorem applyMembers_no_device {s s' : State} {ms : List Member} (h : applyMembers s ms = .ok s')
    {m : Member} (hm : m ∈ ms) (ty : String) : m.kind ≠ .device ty := by
  intro hk
  unfold applyMembers at h
  split at h
  · cases h
  · rename_i ts hts
    obtain ⟨t, hmt, hp⟩ := parseAll_mem hts m hm
    obtain ⟨s₀, s₁, hu⟩ := upperAll_mem h (m, t) hmt
    have hw : ∀ p, t ≠ .whiteout p := by
      intro p ht
      subst ht
      simp only [parse] at hp
      split at hp
      · cases hp
      · rename_i t' _
        cases t' <;> simp_all
    have ho : ∀ d, t ≠ .opq d := by
      intro d ht
      subst ht
      simp only [parse] at hp
      split at hp
      · cases hp
      · rename_i t' _
        cases t' <;> simp_all
    exact upper_device hk hw ho hu

/-- An applied entry is at its path. -/
theorem insert_at (p : Path) (n : Node) (s : State) : insert p n s p = some n := by
  unfold insert
  split <;> simp [set]

/-- Putting an entry leaves paths outside its subtree alone. -/
theorem insert_outside {p q : Path} (n : Node) (s : State) (h : pre p q = false) :
    insert p n s q = s q := by
  have hne : q ≠ p := by intro e; subst e; simp [pre_refl] at h
  unfold insert
  split <;> simp [set, remove, hne, h]

/-! ## DiffIDs and ChainIDs -/

/-- `ChainID(L₀) = DiffID(L₀)` and `ChainID(L₀…Lₙ) = H(ChainID(L₀…Lₙ₋₁), DiffID(Lₙ))`.
The image spec's `H` is the digest of the two digests joined by a space.
`chainNE d ds` is the ChainID of a stack whose newest DiffID is `d` above the
older `ds`, newest first. -/
def chainNE {D : Type} (h : D → D → D) : D → List D → D
  | d, [] => d
  | d, e :: es => h (chainNE h e es) d

/-- The ChainID of DiffIDs listed base first, as manifests list layers. -/
def chainId {D : Type} (h : D → D → D) (ds : List D) : Option D :=
  match ds.reverse with
  | [] => none
  | d :: ds => some (chainNE h d ds)

theorem chainNE_inj {D : Type} {h : D → D → D}
    (hi : ∀ a b c d, h a b = h c d → a = c ∧ b = d) :
    ∀ (xs ys : List D) (a b : D), xs.length = ys.length →
      chainNE h a xs = chainNE h b ys → a = b ∧ xs = ys := by
  intro xs
  induction xs with
  | nil =>
    intro ys a b hl he
    cases ys with
    | nil => exact ⟨he, rfl⟩
    | cons _ _ => simp at hl
  | cons x xs ih =>
    intro ys a b hl he
    cases ys with
    | nil => simp at hl
    | cons y ys =>
      obtain ⟨h1, rfl⟩ := hi _ _ _ _ he
      obtain ⟨rfl, rfl⟩ := ih ys x y (by simpa using hl) h1
      exact ⟨rfl, rfl⟩

/-- With a collision-free `H`, equal ChainIDs of equally long layer lists
mean equal DiffIDs, in the same order. -/
theorem chainId_inj {D : Type} {h : D → D → D}
    (hi : ∀ a b c d, h a b = h c d → a = c ∧ b = d) {xs ys : List D}
    (hl : xs.length = ys.length) (he : chainId h xs = chainId h ys) : xs = ys := by
  unfold chainId at he
  have hl' : xs.reverse.length = ys.reverse.length := by simpa using hl
  suffices xs.reverse = ys.reverse by simpa using this
  revert he hl'
  generalize xs.reverse = rx
  generalize ys.reverse = ry
  intro he hl'
  cases rx with
  | nil => cases ry with
    | nil => rfl
    | cons _ _ => simp at hl'
  | cons x xs => cases ry with
    | nil => simp at hl'
    | cons y ys =>
      simp only [Option.some.injEq] at he
      obtain ⟨rfl, rfl⟩ := chainNE_inj hi xs ys x y (by simpa using hl') he
      rfl

/-! ## Vectors -/

open ModelCheck.Json

def metaJson (m : Meta) : ModelCheck.Json :=
  obj [("uid", num m.uid), ("gid", num m.gid), ("mode", num m.mode), ("mtime", num m.mtime)]

def memberCanonical (m : Member) : Bool := m.path.comps.all Comp.readsAsText

def kindJson : Kind → List (String × ModelCheck.Json)
  | .dir => [("type", str "dir")]
  | .file d => [("type", str "file"), ("data", str d)]
  | .symlink t => [("type", str "symlink"), ("target", str t)]
  | .device ty => [("type", str ty)]

def memberJson (m : Member) : ModelCheck.Json :=
  obj ([("path", str m.path.text)] ++ kindJson m.kind ++ [("meta", metaJson m.attrs)])

def pathText (p : Path) : String := "/".intercalate p

def nodeJson (p : Path) : Node → ModelCheck.Json
  | .dir m => obj [("path", str (pathText p)), ("type", str "dir"), ("meta", metaJson m)]
  | .file d m => obj [("path", str (pathText p)), ("type", str "file"), ("data", str d),
      ("meta", metaJson m)]
  | .link t m => obj [("path", str (pathText p)), ("type", str "symlink"), ("target", str t),
      ("meta", metaJson m)]

def errText : Err → String
  | .archive => "archive"
  | .unsupported => "unsupported"
  | .diffId => "diff-id"
  | .missing => "missing"

/-- Every path a state built from these paths can hold. -/
def allPaths (ps : List Path) : List Path :=
  (ps.flatMap prefixes).eraseDups

/-- The entries of `s` among `ps`, in the order given. -/
def treeJson (s : State) (ps : List Path) : ModelCheck.Json :=
  arr ((allPaths ps).filterMap fun p => (s p).map (nodeJson p))

def targetPaths : Target → List Path
  | .root => []
  | .entry p | .whiteout p | .opq p => [p]

def memberPaths (m : Member) : List Path :=
  match normalize m.path with
  | .ok t => targetPaths t
  | .error _ => []

def resultJson (r : Except Err State) (ps : List Path) : ModelCheck.Json :=
  match r with
  | .ok s => obj [("tree", treeJson s ps)]
  | .error e => obj [("error", str (errText e))]

def m0 : Meta := ⟨0, 0, 420, 1700000000⟩
def mx : Meta := ⟨0, 0, 493, 1700000000⟩
def mu : Meta := ⟨1000, 1000, 384, 1700000001⟩

def raw (cs : List Comp) : RawPath := ⟨false, cs⟩
def nm (ns : List String) : RawPath := raw (ns.map .name)
def file (ns : List String) (d : String) (m : Meta := m0) : Member := ⟨nm ns, .file d, m⟩
def dir (ns : List String) (m : Meta := mx) : Member := ⟨nm ns, .dir, m⟩
def sym (ns : List String) (t : String) : Member := ⟨nm ns, .symlink t, m0⟩
def wh (ns : List String) (x : String) : Member := ⟨raw (ns.map .name ++ [.whiteout x]), .file "", m0⟩
def opq (ns : List String) : Member := ⟨raw (ns.map .name ++ [.opq]), .file "", m0⟩

structure Case where
  name : String
  layers : List Layer

def ok (ms : List Member) : Layer := ⟨ms, true⟩

def caseJson (c : Case) : ModelCheck.Json :=
  let ps := c.layers.flatMap fun l => l.members.flatMap memberPaths
  obj [("name", str c.name),
    ("layers", arr (c.layers.map fun l =>
      obj [("diff_id_ok", bool l.diffIdOk), ("members", arr (l.members.map memberJson))])),
    ("expect", resultJson (applyLayers State.empty c.layers) ps)]

def base : Layer := ok [dir ["etc"], file ["etc", "os-release"] "debian", dir ["usr"],
  dir ["usr", "bin"], file ["usr", "bin", "sh"] "dash" mx, sym ["bin"] "usr/bin",
  dir ["var"], dir ["var", "cache"], file ["var", "cache", "a"] "1", file ["var", "cache", "b"] "2"]

def cases : List Case := [
  ⟨"base", [base]⟩,
  ⟨"implicit-parents", [ok [file ["opt", "app", "run"] "x" mx]]⟩,
  ⟨"overwrite-file", [base, ok [file ["etc", "os-release"] "alpine" mu]]⟩,
  ⟨"whiteout-file", [base, ok [wh ["etc"] "os-release"]]⟩,
  ⟨"whiteout-directory-subtree", [base, ok [wh [] "var"]]⟩,
  ⟨"whiteout-missing-creates-parent", [base, ok [wh ["opt", "x"] "y"]]⟩,
  ⟨"opaque-directory", [base, ok [opq ["var", "cache"], file ["var", "cache", "c"] "3"]]⟩,
  ⟨"opaque-after-entry-keeps-same-layer", [base, ok [file ["var", "cache", "c"] "3", opq ["var", "cache"]]]⟩,
  ⟨"whiteout-after-entry-keeps-same-layer", [base, ok [file ["etc", "hosts"] "h", wh ["etc"] "hosts"]]⟩,
  ⟨"opaque-root", [base, ok [opq [], file ["new"] "n"]]⟩,
  ⟨"directory-over-directory-keeps-children", [base, ok [dir ["var"] mu]]⟩,
  ⟨"file-over-directory-drops-children", [base, ok [file ["var"] "flat"]]⟩,
  ⟨"directory-over-file", [base, ok [dir ["etc", "os-release"], file ["etc", "os-release", "id"] "x"]]⟩,
  ⟨"symlink-mode-is-0777", [ok [⟨nm ["l"], .symlink "/etc", mu⟩]]⟩,
  ⟨"dot-and-empty-components", [ok [⟨raw [.dot, .name "a", .empty, .dot, .name "b"], .file "x", m0⟩]]⟩,
  ⟨"root-directory-member-is-ignored", [ok [⟨raw [.dot], .dir, mu⟩, file ["a"] "x"]]⟩,
  ⟨"root-file-member-is-refused", [ok [⟨raw [.dot], .file "", m0⟩]]⟩,
  ⟨"absolute-path-is-refused", [ok [⟨⟨true, [.name "etc", .name "passwd"]⟩, .file "x", m0⟩]]⟩,
  ⟨"dotdot-is-refused", [ok [⟨raw [.name "a", .dotdot, .name "b"], .file "x", m0⟩]]⟩,
  ⟨"leading-dotdot-is-refused", [ok [⟨raw [.dotdot, .name "etc"], .file "x", m0⟩]]⟩,
  ⟨"dotdot-spelled-as-name-is-refused", [ok [⟨raw [.name ".."], .file "x", m0⟩]]⟩,
  ⟨"dot-spelled-as-name-is-dropped", [ok [⟨raw [.name ".", .name "a"], .file "x", m0⟩]]⟩,
  ⟨"whiteout-spelled-as-name-is-a-whiteout", [base, ok [⟨nm ["etc", ".wh.os-release"], .file "", m0⟩]]⟩,
  ⟨"opaque-spelled-as-whiteout-is-opaque", [base, ok [⟨raw [.name "var", .whiteout ".wh..opq"], .file "", m0⟩]]⟩,
  ⟨"empty-path-is-refused", [ok [⟨raw [], .dir, m0⟩]]⟩,
  ⟨"leading-slash-from-empty-component-is-refused", [ok [⟨raw [.empty, .name "etc"], .file "x", m0⟩]]⟩,
  ⟨"whiteout-of-dotdot-is-refused", [base, ok [⟨raw [.name "etc", .whiteout ".."], .file "", m0⟩]]⟩,
  ⟨"whiteout-of-dot-is-refused", [base, ok [⟨raw [.name "etc", .whiteout "."], .file "", m0⟩]]⟩,
  ⟨"whiteout-of-empty-name-is-refused", [base, ok [⟨raw [.name "etc", .whiteout ""], .file "", m0⟩]]⟩,
  ⟨"whiteout-of-whiteout-name-is-refused", [ok [⟨raw [.whiteout ".wh.x"], .file "", m0⟩]]⟩,
  ⟨"whiteout-prefix-inside-a-path-is-a-name",
    [ok [⟨raw [.name "a", .whiteout "x", .name "b"], .file "y", m0⟩]]⟩,
  ⟨"char-device-is-refused", [ok [⟨nm ["dev", "null"], .device "char", m0⟩]]⟩,
  ⟨"block-device-is-refused", [ok [⟨nm ["dev", "sda"], .device "block", m0⟩]]⟩,
  ⟨"fifo-is-refused", [ok [⟨nm ["run", "fifo"], .device "fifo", m0⟩]]⟩,
  ⟨"entry-below-file-is-refused", [base, ok [file ["etc", "os-release", "x"] "x"]]⟩,
  ⟨"entry-below-symlink-is-refused", [base, ok [file ["bin", "ls"] "x"]]⟩,
  ⟨"whiteout-with-data-is-refused", [ok [⟨raw [.whiteout "x"], .file "data", m0⟩]]⟩,
  ⟨"whiteout-directory-is-refused", [ok [⟨raw [.whiteout "x"], .dir, m0⟩]]⟩,
  ⟨"diff-id-mismatch", [base, ⟨[file ["a"] "x"], false⟩]⟩,
  ⟨"three-layers-in-order", [base, ok [wh ["usr", "bin"] "sh", file ["usr", "bin", "bash"] "bash" mx],
    ok [file ["usr", "bin", "sh"] "bash" mx, wh [] "etc"]]⟩
]

/-- ChainID vectors: the expected expression over the DiffIDs. -/
def chainExpr : List String → Option String :=
  chainId (fun a b => "H(" ++ a ++ "," ++ b ++ ")")

def chainCases : List (List String) := [[], ["d0"], ["d0", "d1"], ["d0", "d1", "d2"], ["d1", "d0"]]

def chainJson (ds : List String) : ModelCheck.Json :=
  obj [("diff_ids", arr (ds.map str)), ("chain_id", (chainExpr ds).elim .null str)]

def document (_ : Nat) : ModelCheck.Json :=
  obj [("schema", num 1), ("model", str "OciLayers"),
    ("implicit_meta", metaJson implicitMeta),
    ("canonical", bool (cases.all fun c => c.layers.all fun l => l.members.all memberCanonical)),
    ("cases", arr (cases.map caseJson)),
    ("chain_ids", arr (chainCases.map chainJson))]

end OciLayers
