import ModelCheck

/-!
# Removed directories in the workspace journal

How the workspace journal keeps, folds and sweeps directories that `rmdir`,
`rename` or a `Remove` edit unlinked. Only directories are modeled. Names are
small numbers, printed as lowercase letters (`0` is `a`).

* Every inode except the root (`1`) has a *link*: its parent directory and
  name, or none once unlinked. An inode is *reachable* if its chain of links
  reaches the root. No operation links an unreachable inode again.
* A directory lists three levels, newest first: the entries recorded since
  the last snapshot (`layer`; `none` records a removal), its numbered base
  entries (`bind`) and the names of its immutable base (`tree`). Resolving a
  path numbers each base entry it passes, as `lookup` does.
* A snapshot builds the reachable namespace, then folds. A reachable
  directory takes its listing as its new base. An unreachable inode the layer
  changed is dropped with its whole *detached tree* (the inodes whose chain
  ends at the same unlinked top) only if every member changed and none is
  held; a kept directory keeps its recorded entries.
* Reopening forgets every handle, repairs what an earlier version left
  (entries of missing directories, links to missing parents) and drops every
  unreachable inode. Snapshots are atomic here, so no cut is pending at a
  reopen. The Rust open repairs every visible row, the base included, then
  finishes a pending local cut, then sweeps; its old-writer regression tests,
  not this model, show that the pending build then succeeds.

The invariant `wf`: every link names an existing directory that binds the
inode under that name; every entry is recorded in an existing directory;
every present numbered entry names an existing inode linked there under that
name; an unnumbered entry has a base to read; links are acyclic; handles name
existing inodes.

`Config` switches off one safeguard at a time. The theorems check the regression
traces on the mutants and on the reference; `ModelCheck.search` checks the
reference to a bound (`vectors/removed-directories.json`).
-/

namespace CasRemovedDirs

/-- An inode number; the root is `1`. -/
abbrev Ino := Nat
/-- An entry name, printed as a lowercase letter (`0` is `a`). -/
abbrev Name := Nat
/-- A path of names below the root. -/
abbrev Path := List Name

/-- The root directory. -/
def root : Ino := 1

/-- A directory inode other than the root. -/
structure Node where
  /-- Its number. -/
  ino : Ino
  /-- Its parent directory and name; `none` once unlinked. -/
  link : Option (Ino × Name)
  /-- The origin path its base lists; `none` if it was created. -/
  src : Option Path
  deriving DecidableEq, Hashable, Repr

/-- Journal state. Each list is sorted by key, without duplicates. -/
structure State where
  /-- Inodes other than the root. -/
  nodes : List Node := []
  /-- Entries recorded since the last snapshot; `none` records a removal. -/
  layer : List ((Ino × Name) × Option Ino) := []
  /-- Numbered base entries. -/
  bind : List ((Ino × Name) × Ino) := []
  /-- Names in each directory's base. -/
  tree : List (Ino × Name) := []
  /-- Inodes changed since the last snapshot. -/
  dirty : List Ino := []
  /-- Lookup references: handle and inode. -/
  held : List (Nat × Ino) := []
  deriving DecidableEq, Hashable, Repr

/-- An operation. Paths are resolved from the root. -/
inductive Op where
  | mkdir (path : Path)
  | rmdir (path : Path)
  | rename (src dst : Path)
  /-- One edit batch `[Remove {path}]`; the directory need not be empty. -/
  | remove (path : Path)
  /-- Look up `path` and keep the reference as `handle`. -/
  | hold (path : Path) (handle : Nat)
  | release (handle : Nat)
  /-- `mkdir` in the held directory, which must be reachable. -/
  | mkdirIn (handle : Nat) (name : Name)
  /-- `rmdir` in the held directory, reachable or not. -/
  | rmdirIn (handle : Nat) (name : Name)
  /-- Capture, build and commit, then fold. -/
  | snapshot
  | reopen
  deriving DecidableEq, Repr

/-- An operation's answer. `badHandle` (a free handle used, or a held one
taken again) is never generated. -/
inductive Res where
  | ok | enoent | eexist | enotempty | einval | corrupt | badHandle
  deriving DecidableEq, Repr

/-- One safeguard per field; the reference has all of them. -/
structure Config where
  /-- The sweep at reopen deletes the entries recorded in a dropped directory. -/
  sweepDropsEntries : Bool := true
  /-- The fold drops whole detached trees, never a held inode's ancestor. -/
  wholeTrees : Bool := true
  /-- The fold keeps the recorded entries of a kept unreachable directory. -/
  keepEntries : Bool := true
  /-- The repair at reopen deletes numbered entries of missing directories, as
  well as recorded ones. Earlier versions left both when they dropped one. -/
  repairBinds : Bool := true
  deriving DecidableEq, Repr

/-- The fixed journal. -/
def reference : Config := {}
/-- M1: the reopen sweep leaves a dropped directory's entries. -/
def keepEntriesOfDropped : Config := { sweepDropsEntries := false }
/-- M2: the fold drops each unheld candidate alone and every recorded entry. -/
def dropHeldAncestors : Config := { wholeTrees := false, keepEntries := false }
/-- M3: whole trees, but a kept directory's recorded entries are forgotten. -/
def forgetRemovedEntries : Config := { keepEntries := false }

/-! ## Sorted lists -/

/-- Natural order as a `Bool`. -/
def ltNat (a b : Nat) : Bool := a < b

/-- Lexicographic order of entry keys. -/
def keyLt (a b : Ino × Name) : Bool := a.1 < b.1 || (a.1 == b.1 && a.2 < b.2)

/-- Lexicographic order of paths; a prefix comes first. -/
def pathLt : Path → Path → Bool
  | [], [] => false
  | [], _ :: _ => true
  | _ :: _, [] => false
  | a :: as, b :: bs => a < b || (a == b && pathLt as bs)

/-- Insert into a sorted list without duplicates. -/
def insertBy {α} [BEq α] (lt : α → α → Bool) (x : α) : List α → List α
  | [] => [x]
  | y :: ys => if x == y then y :: ys else if lt x y then x :: y :: ys else y :: insertBy lt x ys

/-- Sort and remove duplicates. -/
def sortBy {α} [BEq α] (lt : α → α → Bool) (xs : List α) : List α :=
  xs.foldl (fun acc x => insertBy lt x acc) []

/-- Set the value at `k` in a sorted association list. -/
def putAt {β} (k : Ino × Name) (v : β) : List ((Ino × Name) × β) → List ((Ino × Name) × β)
  | [] => [(k, v)]
  | (k', v') :: rest =>
    if k == k' then (k, v) :: rest
    else if keyLt k k' then (k, v) :: (k', v') :: rest
    else (k', v') :: putAt k v rest

/-- The value at `k`. -/
def getAt {β} (k : Ino × Name) (xs : List ((Ino × Name) × β)) : Option β :=
  (xs.find? (·.1 == k)).map (·.2)

/-- Insert or replace a node, by inode number. -/
def putNode (x : Node) : List Node → List Node
  | [] => [x]
  | y :: ys =>
    if x.ino == y.ino then x :: ys else if x.ino < y.ino then x :: y :: ys else y :: putNode x ys

/-- Insert or replace a handle. -/
def putHeld (h : Nat × Ino) : List (Nat × Ino) → List (Nat × Ino)
  | [] => [h]
  | g :: gs => if h.1 == g.1 then h :: gs else if h.1 < g.1 then h :: g :: gs else g :: putHeld h gs

/-- The least number from `i` on not in `used`, within `fuel` tries. -/
def firstFree (used : List Nat) : Nat → Nat → Nat
  | 0, i => i
  | f + 1, i => if used.contains i then firstFree used f (i + 1) else i

/-- The last name of a path and the path of its parent. -/
def split (p : Path) : Option (Path × Name) :=
  match p.reverse with
  | [] => none
  | n :: r => some (r.reverse, n)

/-- The names directly under `p` in the origin. -/
def kids (origin : List Path) (p : Path) : List Name :=
  sortBy ltNat (origin.filterMap fun q =>
    match q.drop p.length with
    | [n] => if p.isPrefixOf q then some n else none
    | _ => none)

/-- The origin's paths strictly under `p`, relative to `p`. -/
def below (origin : List Path) (p : Path) : List Path :=
  origin.filterMap fun q =>
    if p.isPrefixOf q && p.length < q.length then some (q.drop p.length) else none

/-! ## Queries -/

namespace State

/-- The node of `i`. -/
def node? (s : State) (i : Ino) : Option Node := s.nodes.find? (·.ino == i)

/-- Whether `i` is the root or has a node. -/
def has (s : State) (i : Ino) : Bool := i == root || s.nodes.any (·.ino == i)

/-- The parent of `i`, if linked. -/
def parent? (s : State) (i : Ino) : Option Ino := (s.node? i).bind fun x => x.link.map (·.1)

/-- The origin path whose children `d`'s unnumbered base entries are. -/
def src? (s : State) (d : Ino) : Option Path :=
  if d == root then some [] else (s.node? d).bind (·.src)

/-- Enough steps for any acyclic chain of links. -/
def fuel (s : State) : Nat := s.nodes.length + 1

/-- What `n` names in `d`: absent (`none`), an unnumbered base entry
(`some none`) or an inode (`some (some i)`). -/
def entry (s : State) (d : Ino) (n : Name) : Option (Option Ino) :=
  match getAt (d, n) s.layer with
  | some (some i) => some (some i)
  | some none => none
  | none =>
    match getAt (d, n) s.bind with
    | some i => some (some i)
    | none => if s.tree.contains (d, n) then some none else none

/-- Whether `n` is present in `d`. -/
def present (s : State) (d : Ino) (n : Name) : Bool := (s.entry d n).isSome

/-- The sorted names present in `d`. -/
def names (s : State) (d : Ino) : List Name :=
  (sortBy ltNat (s.layer.filterMap (fun e => if e.1.1 == d then some e.1.2 else none) ++
    s.bind.filterMap (fun e => if e.1.1 == d then some e.1.2 else none) ++
    s.tree.filterMap (fun e => if e.1 == d then some e.2 else none))).filter (s.present d)

/-- Follow links from `i`: `some true` at the root, `some false` at an
unlinked inode, `none` at a missing inode or a cycle. -/
def chain (s : State) : Nat → Ino → Option Bool
  | 0, _ => none
  | f + 1, i =>
    if i == root then some true else
    match s.node? i with
    | none => none
    | some x =>
      match x.link with
      | none => some false
      | some (p, _) => s.chain f p

/-- Whether `i` is linked to the root; `none` where Rust reports corruption. -/
def linked? (s : State) (i : Ino) : Option Bool := s.chain s.fuel i

/-- Whether the chain of `i` reaches the root. -/
def reachable (s : State) (i : Ino) : Bool := s.linked? i == some true

/-- The link count `directory_link_count` and a mount's `st_nlink` report for
directory `d`: two plus one per subdirectory it lists while a path reaches it,
and zero once none does, as for a directory `rmdir` removed. Only directories
are modeled, so every listed name is a subdirectory. -/
def nlink (s : State) (d : Ino) : Nat := if s.reachable d then 2 + (s.names d).length else 0

/-- The link count of the directory handle `h` holds. -/
def heldNlink (s : State) (h : Nat) : Option Nat := (s.held.lookup h).map s.nlink

/-- The unlinked top of `i`'s detached tree. -/
def top (s : State) : Nat → Ino → Option Ino
  | 0, _ => none
  | f + 1, i =>
    if i == root then none else
    match s.node? i with
    | none => none
    | some x =>
      match x.link with
      | none => some i
      | some (p, _) => s.top f p

/-- Whether `d` is `x` or under it. -/
def within (s : State) (x : Ino) : Nat → Ino → Bool
  | 0, _ => false
  | f + 1, d =>
    d == x ||
      match s.parent? d with
      | some p => s.within x f p
      | none => false

/-- The path of `i` by its links. -/
def pathOf (s : State) : Nat → Ino → Option Path
  | 0, _ => none
  | f + 1, i =>
    if i == root then some [] else
    match s.node? i with
    | some { link := some (p, n), .. } => (s.pathOf f p).map (· ++ [n])
    | _ => none

/-- Every inode number the state mentions. -/
def mentioned (s : State) : List Ino :=
  s.nodes.flatMap (fun x => x.ino :: (x.link.map (·.1)).toList) ++
    s.layer.flatMap (fun e => e.1.1 :: e.2.toList) ++
    s.bind.flatMap (fun e => [e.1.1, e.2]) ++ s.tree.map (·.1) ++ s.dirty ++
    s.held.map (·.2)

/-- An inode number the state does not mention. -/
def fresh (s : State) : Ino := firstFree s.mentioned (s.mentioned.length + 1) 2

end State

/-- The initial state: the origin's top-level names are the root's base. -/
def init (origin : List Path) : State := { tree := (kids origin []).map (root, ·) }

/-! ## Operations -/

/-- Number `n` in `d` if it is an unnumbered base entry, as `child_ino` does,
and return the inode it names. -/
def child (origin : List Path) (s : State) (d : Ino) (n : Name) : Option (State × Ino) :=
  match s.entry d n with
  | none => none
  | some (some i) => some (s, i)
  | some none =>
    let i := s.fresh
    let src := (s.src? d).map (· ++ [n])
    let base := match src with
      | some p => kids origin p
      | none => []
    some ({ s with
      nodes := putNode { ino := i, link := some (d, n), src } s.nodes
      bind := putAt (d, n) i s.bind
      tree := base.foldl (fun t c => insertBy keyLt (i, c) t) s.tree }, i)

/-- Resolve `path` from `d`, numbering each component. A missing component
keeps the numbering done so far. -/
def resolve (origin : List Path) : State → Ino → Path → State × Option Ino
  | s, d, [] => (s, some d)
  | s, d, n :: rest =>
    match child origin s d n with
    | none => (s, none)
    | some (s', i) => resolve origin s' i rest

/-- Mark inodes changed. -/
def touch (s : State) (is : List Ino) : State :=
  { s with dirty := is.foldl (fun d i => insertBy ltNat i d) s.dirty }

/-- Unlink `c`, bound as `n` in `d`: record the removal, clear the link. -/
def unlink (s : State) (d : Ino) (n : Name) (c : Ino) : State :=
  touch { s with
    layer := putAt (d, n) none s.layer
    nodes := s.nodes.map fun x => if x.ino == c then { x with link := none } else x } [c, d]

/-- Create `n` in `d`. -/
def mkdirAt (s : State) (d : Ino) (n : Name) : State × Res :=
  if s.present d n then (s, .eexist) else
  let i := s.fresh
  (touch { s with
    nodes := putNode { ino := i, link := some (d, n), src := none } s.nodes
    layer := putAt (d, n) (some i) s.layer } [i, d], .ok)

/-- Remove the empty directory `n` from `d`. -/
def rmdirAt (origin : List Path) (s : State) (d : Ino) (n : Name) : State × Res :=
  match child origin s d n with
  | none => (s, .enoent)
  | some (s, c) => if (s.names c).isEmpty then (unlink s d n c, .ok) else (s, .enotempty)

/-- Move `x` from `fn` in `fd` to `tn` in `td`. -/
def move (s : State) (fd : Ino) (fn : Name) (td : Ino) (tn : Name) (x : Ino) : State :=
  touch { s with
    layer := putAt (td, tn) (some x) (putAt (fd, fn) none s.layer)
    nodes := s.nodes.map fun y => if y.ino == x then { y with link := some (td, tn) } else y }
    [x, fd, td]

/-- `rename src dst`. -/
def rename (origin : List Path) (s : State) (src dst : Path) : State × Res :=
  match split src, split dst with
  | some (fp, fn), some (tp, tn) =>
    match resolve origin s root fp with
    | (s, none) => (s, .enoent)
    | (s, some fd) =>
      match resolve origin s root tp with
      | (s, none) => (s, .enoent)
      | (s, some td) =>
        match child origin s fd fn with
        | none => (s, .enoent)
        | some (s, x) =>
          if src == dst then (s, .ok)
          else if s.within x s.fuel td then (s, .einval)
          else
            match child origin s td tn with
            | none => (move s fd fn td tn x, .ok)
            | some (s, y) =>
              if y == x then (s, .ok)
              else if !(s.names y).isEmpty then (s, .enotempty)
              else (move (unlink s td tn y) fd fn td tn x, .ok)
  | _, _ => (s, .einval)

/-- Drop the inodes `xs`: their rows, the numbered entries bound to them, and
(with `entries`) the entries recorded in them. -/
def drop (entries : Bool) (xs : List Ino) (s : State) : State :=
  { s with
    nodes := s.nodes.filter fun x => !xs.contains x.ino
    layer := if entries then s.layer.filter (fun e => !xs.contains e.1.1) else s.layer
    bind := s.bind.filter fun e => !xs.contains e.2 && (!entries || !xs.contains e.1.1)
    tree := s.tree.filter fun e => !xs.contains e.1
    dirty := s.dirty.filter fun i => !xs.contains i }

/-- The build fails on an entry of a missing directory, or a changed inode
linked to a missing parent. -/
def builds (s : State) : Bool :=
  s.layer.all (fun e => s.has e.1.1) &&
    s.dirty.all fun i =>
      match s.parent? i with
      | some p => s.has p
      | none => true

/-- The inodes a fold drops: changed and unreachable, by whole detached tree
when `wholeTrees`, never held. -/
def garbage (cfg : Config) (s : State) : List Ino :=
  let held := s.held.map (·.2)
  let cands := s.dirty.filter fun i => s.has i && !s.reachable i
  if cfg.wholeTrees then
    cands.filter fun x =>
      match s.top s.fuel x with
      | none => false
      | some t =>
        s.nodes.all fun y => s.top s.fuel y.ino != some t || (cands.contains y.ino && !held.contains y.ino)
  else cands.filter fun x => !held.contains x

/-- Fold the layer after its cut committed. Recorded entries update the
numbered entries first; a reachable directory's listing becomes its base. -/
def fold (cfg : Config) (s : State) : State :=
  let dirs := root :: (s.nodes.filter (s.reachable ·.ino)).map (·.ino)
  let bind := s.layer.foldl (fun b e =>
    match e.2 with
    | some i => putAt e.1 i b
    | none => b.filter (·.1 != e.1)) s.bind
  let tree := dirs.foldl (fun t d => (s.names d).foldl (fun t n => insertBy keyLt (d, n) t) t)
    (s.tree.filter fun e => !dirs.contains e.1)
  let layer := if cfg.keepEntries then s.layer.filter (fun e => !dirs.contains e.1.1) else []
  { drop true (garbage cfg s) { s with bind, tree, layer } with dirty := [] }

/-- Capture, build, commit and fold, in one step. -/
def snapshot (cfg : Config) (s : State) : State × Res :=
  if builds s then (fold cfg s, .ok) else (s, .corrupt)

/-- `x`, unlinked if its parent is missing. -/
def State.detach (s : State) (x : Node) : Node :=
  match x.link with
  | some (p, _) => if s.has p then x else { x with link := none }
  | none => x

/-- Delete the entries of missing directories and unlink inodes whose parent is
missing. A base belongs to its inode's row, so no base entry outlives it. -/
def repair (binds : Bool) (s : State) : State :=
  { s with
    layer := s.layer.filter fun e => s.has e.1.1
    bind := if binds then s.bind.filter (fun e => s.has e.1.1) else s.bind
    tree := s.tree.filter fun e => s.has e.1
    nodes := s.nodes.map s.detach }

/-- Drop every unreachable inode. -/
def sweep (entries : Bool) (s : State) : State :=
  drop entries ((s.nodes.filter fun x => !s.reachable x.ino).map (·.ino)) s

/-- Restart: no handles, then repair, then sweep. Changed inodes stay changed. -/
def reopen (cfg : Config) (s : State) : State :=
  sweep cfg.sweepDropsEntries (repair cfg.repairBinds { s with held := [] })

/-- One operation. -/
def step (cfg : Config) (origin : List Path) (s : State) : Op → State × Res
  | .mkdir path =>
    match split path with
    | none => (s, .einval)
    | some (pp, n) =>
      match resolve origin s root pp with
      | (s, none) => (s, .enoent)
      | (s, some d) => mkdirAt s d n
  | .rmdir path =>
    match split path with
    | none => (s, .einval)
    | some (pp, n) =>
      match resolve origin s root pp with
      | (s, none) => (s, .enoent)
      | (s, some d) => rmdirAt origin s d n
  | .rename src dst => rename origin s src dst
  | .remove path =>
    match split path with
    | none => (s, .einval)
    | some (pp, n) =>
      match resolve origin s root pp with
      | (s, none) => (s, .enoent)
      | (s, some d) =>
        match child origin s d n with
        | none => (s, .enoent)
        | some (s, c) => (unlink s d n c, .ok)
  | .hold path h =>
    if s.held.any (·.1 == h) then (s, .badHandle) else
    match resolve origin s root path with
    | (s, none) => (s, .enoent)
    | (s, some i) => ({ s with held := putHeld (h, i) s.held }, .ok)
  | .release h =>
    if s.held.any (·.1 == h) then ({ s with held := s.held.filter (·.1 != h) }, .ok)
    else (s, .badHandle)
  | .mkdirIn h n =>
    match s.held.find? (·.1 == h) with
    | none => (s, .badHandle)
    | some (_, d) =>
      match s.linked? d with
      | some true => mkdirAt s d n
      | some false => (s, .enoent)
      | none => (s, .corrupt)
  | .rmdirIn h n =>
    match s.held.find? (·.1 == h) with
    | none => (s, .badHandle)
    | some (_, d) => if s.has d then rmdirAt origin s d n else (s, .corrupt)
  | .snapshot => snapshot cfg s
  | .reopen => (reopen cfg s, .ok)

/-! ## Properties -/

/-- The invariant; see the module docstring. -/
def wf (s : State) : Bool :=
  let dirs := root :: s.nodes.map (·.ino)
  s.nodes.all (fun x => x.ino != root &&
    match x.link with
    | none => true
    | some (p, n) => s.has p && s.entry p n == some (some x.ino)) &&
  s.layer.all (fun e => s.has e.1.1) && s.bind.all (fun e => s.has e.1.1) &&
  s.tree.all (fun e => s.has e.1) &&
  dirs.all (fun d => (s.names d).all fun n =>
    match s.entry d n with
    | some (some i) => (s.node? i).any (·.link == some (d, n))
    | some none => (s.src? d).isSome
    | none => true) &&
  s.nodes.all (fun x => (s.linked? x.ino).isSome) &&
  s.held.all (fun h => s.has h.2)

/-- The directory paths a walk of present entries reaches from `d`. -/
def walkTree (origin : List Path) (s : State) : Nat → Ino → Path → List Path
  | 0, _, _ => []
  | f + 1, d, pre => (s.names d).flatMap fun n =>
    let here := pre ++ [n]
    match s.entry d n with
    | some (some i) => here :: walkTree origin s f i here
    | some none =>
      here :: match s.src? d with
        | some p => (below origin (p ++ [n])).map (here ++ ·)
        | none => []
    | none => []

/-- The tree a snapshot commits: sorted directory paths, without the root. -/
def committed (origin : List Path) (s : State) : List Path :=
  sortBy pathLt (walkTree origin s s.fuel root [])

/-- The same paths, found from each reachable inode's links instead. -/
def linkedPaths (origin : List Path) (s : State) : List Path :=
  let dirs := root :: (s.nodes.filter (s.reachable ·.ino)).map (·.ino)
  sortBy pathLt (dirs.flatMap fun d =>
    match s.pathOf s.fuel d with
    | none => []
    | some pd =>
      (if d == root then [] else [pd]) ++ (s.names d).flatMap fun n =>
        match s.entry d n with
        | some none =>
          (pd ++ [n]) :: match s.src? d with
            | some p => (below origin (p ++ [n])).map ((pd ++ [n]) ++ ·)
            | none => []
        | _ => [])

/-- What a transition must keep: no corruption; the invariant; the committed
tree is the reachable namespace; a fold or reopen keeps that namespace; a
snapshot keeps each held directory, its listing and whether it is linked. -/
def keeps (origin : List Path) (s : State) (op : Op) (s' : State) (r : Res) : Bool :=
  r != .corrupt && wf s' && committed origin s' == linkedPaths origin s' &&
    match op with
    | .snapshot =>
      committed origin s' == committed origin s &&
        s.held.all fun h => s'.has h.2 && s'.names h.2 == s.names h.2 && s'.linked? h.2 == s.linked? h.2
    | .reopen => committed origin s' == committed origin s
    | _ => true

/-- A transition that does not keep `keeps`. -/
def breaks (origin : List Path) (s : State) (op : Op) (s' : State) (r : Res) : Bool :=
  !keeps origin s op s' r

/-- Reopening with `cfg` turns `s` into a well-formed state whose next
snapshot succeeds. -/
def recoversWith (cfg : Config) (s : State) : Bool :=
  let t := reopen cfg s
  wf t && (snapshot cfg t).2 == .ok

/-- The fixed reopen turns `s` into a well-formed state whose next snapshot
succeeds. -/
def recovers (s : State) : Bool := recoversWith reference s

/-- The state after `ops`. -/
def final (cfg : Config) (origin : List Path) (ops : List Op) : State :=
  ops.foldl (fun s op => (step cfg origin s op).1) (init origin)

/-- Whether some step of `ops` breaks `keeps`. -/
def violates (cfg : Config) (origin : List Path) (ops : List Op) : Bool :=
  go (init origin) ops
where
  go (s : State) : List Op → Bool
    | [] => false
    | op :: rest =>
      let (s', r) := step cfg origin s op
      !keeps origin s op s' r || go s' rest

/-! ## Directory removal regressions -/

/-- Origin `a`, `a/a`. -/
def originAA : List Path := [[0], [0, 0]]
/-- Origin `a`, `a/b`. -/
def originAB : List Path := [[0], [0, 1]]

/-- Remove an empty subtree: the reopen sweep drops `a`
and, under M1, leaves the removal of `a/a` recorded in it. -/
def issueOne : List Op := [.mkdir [0], .mkdir [0, 0], .rmdir [0, 0], .rmdir [0], .reopen]

/-- Remove the parent of a held directory: under M2 the fold drops `a` though `a/b`
is held below it. -/
def issueTwo : List Op := [.hold [0, 1] 0, .remove [0], .snapshot]

/-- From `a/a`: under M3 the held, removed `a` lists `a` again after the fold. -/
def resurrection : List Op := [.hold [0] 0, .rmdir [0, 0], .rmdir [0], .snapshot]

/-- M1's shortest trace: `remove` unlinks `a` with `a/a` still in it. -/
def shortestOne : List Op := [.mkdir [0], .mkdir [0, 0], .remove [0], .reopen]

/-- Under M1 from `a/b`, reopen leaves the numbered entry `b` of the dropped `a`
(`b` itself moved to the root). -/
def orphanBinding : List Op := [.rename [0, 1] [1], .rmdir [0], .reopen]

theorem issueOne_breaks_m1 : violates keepEntriesOfDropped [] issueOne = true := by decide
theorem issueOne_reference : violates reference [] issueOne = false := by decide
theorem issueOne_m1_not_wf : wf (final keepEntriesOfDropped [] issueOne) = false := by decide
theorem issueOne_m1_build_fails :
    (snapshot reference (final keepEntriesOfDropped [] issueOne)).2 = .corrupt := by decide
theorem issueOne_recovers : recovers (final keepEntriesOfDropped [] issueOne) = true := by decide

theorem issueTwo_breaks_m2 : violates dropHeldAncestors originAB issueTwo = true := by decide
theorem issueTwo_reference : violates reference originAB issueTwo = false := by decide
theorem issueTwo_m2_held_corrupt :
    (final dropHeldAncestors originAB issueTwo).linked? 3 = none := by decide
theorem issueTwo_recovers : recovers (final dropHeldAncestors originAB issueTwo) = true := by decide

theorem resurrection_breaks_m3 : violates forgetRemovedEntries originAA resurrection = true := by
  decide
theorem resurrection_reference : violates reference originAA resurrection = false := by decide
theorem resurrection_m3_lists_again :
    (final forgetRemovedEntries originAA resurrection).names 2 = [0] := by decide
theorem resurrection_reference_empty :
    (final reference originAA resurrection).names 2 = [] := by decide
/-- A directory removed while held, by `rmdir` or under a removed parent,
reports no links, also after the snapshot that folds its layer. -/
theorem nlink_unreachable (s : State) (d : Ino) (h : s.reachable d = false) :
    State.nlink s d = 0 := by
  simp [State.nlink, h]
theorem resurrection_held_nlink :
    (final reference originAA resurrection).heldNlink 0 = some 0 := by decide
theorem issueTwo_held_nlink :
    (final reference originAB issueTwo).heldNlink 0 = some 0 := by decide
theorem resurrection_recovers :
    recovers (final forgetRemovedEntries originAA resurrection) = true := by decide

theorem shortestOne_breaks_m1 : violates keepEntriesOfDropped [] shortestOne = true := by decide
theorem shortestOne_reference : violates reference [] shortestOne = false := by decide
theorem shortestOne_recovers : recovers (final keepEntriesOfDropped [] shortestOne) = true := by
  decide

theorem orphanBinding_breaks_m1 : violates keepEntriesOfDropped originAB orphanBinding = true := by
  decide
theorem orphanBinding_reference : violates reference originAB orphanBinding = false := by decide
theorem orphanBinding_recovers :
    recovers (final keepEntriesOfDropped originAB orphanBinding) = true := by decide
/-- Without deleting numbered entries of missing directories, the repair leaves
the binding of `b` in the dropped `a`; the next snapshot still succeeds. -/
theorem orphanBinding_needs_bind_repair :
    recoversWith { repairBinds := false } (final keepEntriesOfDropped originAB orphanBinding) =
      false ∧
    (snapshot reference (reopen { repairBinds := false }
      (final keepEntriesOfDropped originAB orphanBinding))).2 = .ok := by decide

/-! ## General laws of the fixed reopen

For every state whose nodes do not include the root, the fixed reopen leaves
no handle, no entry recorded, numbered or based in a missing directory, and no
link to a missing parent. The rest of `wf` after recovery (each link bound
under its name, acyclic chains) is checked to a bound only. -/

/-- The inodes a sweep drops. -/
def unreachables (s : State) : List Ino := (s.nodes.filter fun x => !s.reachable x.ino).map (·.ino)

theorem sweep_eq (e : Bool) (s : State) : sweep e s = drop e (unreachables s) s := rfl

theorem node?_spec {s : State} {i : Ino} {x : Node} (h : s.node? i = some x) :
    x ∈ s.nodes ∧ x.ino = i := by
  unfold State.node? at h
  exact ⟨List.mem_of_find?_eq_some h, by simpa using List.find?_some h⟩

theorem has_of_node? {s : State} {i : Ino} {x : Node} (h : s.node? i = some x) :
    s.has i = true := by
  obtain ⟨mem, rfl⟩ := node?_spec h
  simp only [State.has, Bool.or_eq_true, List.any_eq_true, beq_iff_eq]
  exact Or.inr ⟨x, mem, rfl⟩

theorem has_of_chain {s : State} {f : Nat} {i : Ino} {b : Bool} (h : s.chain f i = some b) :
    s.has i = true := by
  cases f with
  | zero => simp [State.chain] at h
  | succ f =>
    unfold State.chain at h
    by_cases hr : (i == root) = true
    · simp [State.has, hr]
    · rw [ite_eq_right hr] at h
      cases hn : s.node? i with
      | none => simp [hn] at h
      | some x => exact has_of_node? hn

theorem chain_mono (s : State) :
    ∀ (f : Nat) (i : Ino) (b : Bool), s.chain f i = some b → s.chain (f + 1) i = some b
  | 0, _, _, h => by simp [State.chain] at h
  | f + 1, i, b, h => by
    unfold State.chain at h ⊢
    by_cases hr : (i == root) = true
    · rw [ite_eq_left hr] at h ⊢; exact h
    · rw [ite_eq_right hr] at h ⊢
      cases hn : s.node? i with
      | none => simp [hn] at h
      | some x =>
        rw [hn] at h
        simp only at h ⊢
        rcases hl : x.link with _ | ⟨p, n⟩
        · rw [hl] at h; exact h
        · rw [hl] at h; exact chain_mono s f p b h

theorem drop_has {e : Bool} {xs : List Ino} {s : State} {d : Ino} (h : s.has d = true)
    (keep : xs.contains d = false) : (drop e xs s).has d = true := by
  simp only [State.has, drop, Bool.or_eq_true, List.any_eq_true, beq_iff_eq, List.mem_filter] at h ⊢
  rcases h with h | ⟨x, mem, rfl⟩
  · exact Or.inl h
  · exact Or.inr ⟨x, ⟨mem, by simpa using keep⟩, rfl⟩

theorem find?_filter_keep (xs : List Ino) (i : Ino) (keep : xs.contains i = false) :
    ∀ l : List Node,
      (l.filter fun x => !xs.contains x.ino).find? (·.ino == i) = l.find? (·.ino == i)
  | [] => rfl
  | y :: ys => by
    have ih := find?_filter_keep xs i keep ys
    by_cases hyi : y.ino = i
    · subst hyi
      simp_all
    · by_cases hy : y.ino ∈ xs
      · simp_all
      · simp_all

theorem drop_node? {e : Bool} {xs : List Ino} {s : State} {i : Ino} (keep : xs.contains i = false) :
    (drop e xs s).node? i = s.node? i :=
  find?_filter_keep xs i keep s.nodes

theorem unreachables_contains {s : State} {i : Ino} (h : (unreachables s).contains i = true) :
    s.reachable i = false := by
  simp only [unreachables, List.contains_iff_mem, List.mem_map, List.mem_filter] at h
  obtain ⟨y, ⟨_, hy⟩, rfl⟩ := h
  simpa using hy

/-- After a sweep, every link names an inode that exists. -/
theorem sweep_links (e : Bool) (s : State) (hroot : ∀ x ∈ s.nodes, x.ino ≠ root)
    {i : Ino} {x : Node} {p : Ino} {n : Name} (hx : (sweep e s).node? i = some x)
    (hl : x.link = some (p, n)) : (sweep e s).has p = true := by
  rw [sweep_eq] at hx ⊢
  obtain ⟨mem, hi⟩ := node?_spec hx
  simp only [drop, List.mem_filter, Bool.not_eq_true'] at mem
  have keep : (unreachables s).contains i = false := by rw [← hi]; simpa using mem.2
  rw [drop_node? keep] at hx
  have reach : s.reachable i = true := by
    cases hr : s.reachable i with
    | true => rfl
    | false =>
      have : (unreachables s).contains i = true := by
        simp only [unreachables, List.contains_iff_mem, List.mem_map, List.mem_filter]
        exact ⟨x, ⟨mem.1, by simp [hi, hr]⟩, hi⟩
      rw [this] at keep; cases keep
  have hne : (i == root) = false := by
    have := hroot x mem.1; rw [hi] at this; simpa using this
  simp only [State.reachable, State.linked?, State.fuel] at reach
  have up : s.chain s.nodes.length p = some true := by
    have := reach
    simp only [beq_iff_eq] at this
    unfold State.chain at this
    rw [ite_eq_right (by simp [hne])] at this
    rw [hx] at this
    simp only [hl] at this
    exact this
  have reachP : s.reachable p = true := by
    simp only [State.reachable, State.linked?, State.fuel, chain_mono s _ p true up]; rfl
  apply drop_has (has_of_chain up)
  cases hc : (unreachables s).contains p with
  | false => rfl
  | true => rw [unreachables_contains hc] at reachP; cases reachP

theorem detach_ino (s : State) (x : Node) : (s.detach x).ino = x.ino := by
  unfold State.detach
  split
  · split <;> rfl
  · rfl

theorem repair_has (b : Bool) (s : State) (d : Ino) : (repair b s).has d = s.has d := by
  simp only [State.has, repair, List.any_map, Function.comp_def, detach_ino]

theorem repair_nodes_ino (b : Bool) (s : State) (hroot : ∀ x ∈ s.nodes, x.ino ≠ root) :
    ∀ x ∈ (repair b s).nodes, x.ino ≠ root := by
  intro x hx
  simp only [repair, List.mem_map] at hx
  obtain ⟨z, hz, rfl⟩ := hx
  rw [detach_ino]; exact hroot z hz

/-- Every recorded, numbered and base entry is in a directory that exists. -/
def EntryDirs (t : State) : Prop :=
  (∀ e ∈ t.layer, t.has e.1.1 = true) ∧ (∀ e ∈ t.bind, t.has e.1.1 = true) ∧
    ∀ e ∈ t.tree, t.has e.1 = true

/-- Dropping inodes with the entries recorded in them keeps `EntryDirs`. -/
theorem drop_entry_dirs (xs : List Ino) (r : State) (h : EntryDirs r) :
    EntryDirs (drop true xs r) := by
  obtain ⟨hl, hb, ht⟩ := h
  refine ⟨fun e he => ?_, fun e he => ?_, fun e he => ?_⟩
  · simp only [drop, ite_true, List.mem_filter] at he
    exact drop_has (hl e he.1) (by simpa using he.2)
  · simp only [drop, List.mem_filter, Bool.and_eq_true] at he
    exact drop_has (hb e he.1) (by simpa using he.2.2)
  · simp only [drop, List.mem_filter] at he
    exact drop_has (ht e he.1) (by simpa using he.2)

/-- The fixed repair leaves no entry in a missing directory. -/
theorem repair_entry_dirs (s : State) : EntryDirs (repair true s) := by
  refine ⟨fun e he => ?_, fun e he => ?_, fun e he => ?_⟩ <;>
    simp only [repair, ite_true, List.mem_filter] at he <;> rw [repair_has] <;> exact he.2

theorem reopen_eq (s : State) :
    reopen reference s = drop true (unreachables (repair true { s with held := [] }))
      (repair true { s with held := [] }) := rfl

/-- The fixed reopen forgets every handle. -/
theorem reopen_held (s : State) : (reopen reference s).held = [] := by
  rw [reopen_eq]; rfl

/-- After the fixed reopen, every link names an inode that exists. -/
theorem reopen_links (s : State) (hroot : ∀ x ∈ s.nodes, x.ino ≠ root) {i : Ino} {x : Node}
    {p : Ino} {n : Name} (hx : (reopen reference s).node? i = some x)
    (hl : x.link = some (p, n)) : (reopen reference s).has p = true := by
  rw [reopen_eq, ← sweep_eq] at hx ⊢
  have hr := repair_nodes_ino true { s with held := [] } hroot
  exact sweep_links true (repair true { s with held := [] }) hr hx hl

/-- After the fixed reopen, every recorded, numbered and base entry is in a
directory that exists. -/
theorem reopen_entry_dirs (s : State) : EntryDirs (reopen reference s) := by
  rw [reopen_eq]
  exact drop_entry_dirs _ _ (repair_entry_dirs _)

/-! ## Vectors -/

namespace Vectors

open ModelCheck (Json Found search)

/-- A name as a lowercase letter. -/
def letter (n : Name) : String := String.singleton (Char.ofNat (97 + n))

/-- A path as `a/b`. -/
def pathStr (p : Path) : String := "/".intercalate (p.map letter)

/-- Paths as JSON strings. -/
def pathsJson (ps : List Path) : Json := .arr (ps.map fun p => .str (pathStr p))

/-- An answer as JSON. -/
def resStr : Res → String
  | .ok => "ok"
  | .enoent => "ENOENT"
  | .eexist => "EEXIST"
  | .enotempty => "ENOTEMPTY"
  | .einval => "EINVAL"
  | .corrupt => "corrupt"
  | .badHandle => "bad-handle"

/-- An operation's fields. -/
def opFields : Op → List (String × Json)
  | .mkdir p => [("op", .str "mkdir"), ("path", .str (pathStr p))]
  | .rmdir p => [("op", .str "rmdir"), ("path", .str (pathStr p))]
  | .rename a b => [("op", .str "rename"), ("from", .str (pathStr a)), ("to", .str (pathStr b))]
  | .remove p => [("op", .str "remove"), ("path", .str (pathStr p))]
  | .hold p h => [("op", .str "hold"), ("path", .str (pathStr p)), ("handle", .num h)]
  | .release h => [("op", .str "release"), ("handle", .num h)]
  | .mkdirIn h n => [("op", .str "mkdir_in"), ("handle", .num h), ("name", .str (letter n))]
  | .rmdirIn h n => [("op", .str "rmdir_in"), ("handle", .num h), ("name", .str (letter n))]
  | .snapshot => [("op", .str "snapshot")]
  | .reopen => [("op", .str "reopen")]

/-- What a replay compares after a step: the answer, the reachable tree and
each held directory. -/
def observe (origin : List Path) (s : State) (r : Res) : List (String × Json) :=
  [("result", .str (resStr r)), ("tree", pathsJson (committed origin s)),
   ("held", .arr (s.held.map fun h => .obj [("handle", .num h.1),
     ("linked", .bool (s.reachable h.2)),
     ("names", .arr ((s.names h.2).map fun n => .str (letter n))),
     ("nlink", .num (s.nlink h.2))]))]

/-- The reference's steps of `ops`. -/
def stepsJson (origin : List Path) : State → List Op → List Json
  | _, [] => []
  | s, op :: rest =>
    let (s', r) := step reference origin s op
    .obj (opFields op ++ observe origin s' r) :: stepsJson origin s' rest

/-- One trace. -/
def traceJson (name why : String) (origin : List Path) (ops : List Op) : Json :=
  .obj [("name", .str name), ("why", .str why), ("origin", pathsJson origin),
    ("steps", .arr (stepsJson origin (init origin) ops))]

/-- Paths of one to `depth` of the first `names` names. -/
def paths (names : Nat) : Nat → List Path
  | 0 => []
  | d + 1 => (List.range names).flatMap fun n => [n] :: (paths names d).map (n :: ·)

/-- Names of the bounded search. -/
def searchNames : Nat := 2
/-- Path depth of the bounded search. -/
def searchDepth : Nat := 2
/-- Most inodes besides the root in a searched state. -/
def maxInodes : Nat := 4

/-- The labels tried in every state, in order; one handle, `0`. -/
def alphabet : List Op :=
  let ps := paths searchNames searchDepth
  let ns := List.range searchNames
  ps.map (.hold · 0) ++ [.release 0] ++ ps.map .mkdir ++ ps.map .rmdir ++
    ps.flatMap (fun a => (ps.filter (· != a)).map (.rename a)) ++ ps.map .remove ++
    ns.map (.mkdirIn 0) ++ ns.map (.rmdirIn 0) ++ [.snapshot, .reopen]

/-- Breadth-first search of `cfg` from `origin`. Steps with a bad handle, or
to more than `maxInodes` inodes, are not taken. -/
def bounded (cfg : Config) (origin : List Path) (bad : State → Op → State → Res → Bool)
    (depth : Nat) : Found Op :=
  search (init origin)
    (fun s op => let (s', r) := step cfg origin s op; (s', (r, decide (maxInodes < s'.nodes.length))))
    alphabet (fun o => o.1 == .badHandle || o.2) (fun s op s' o => bad s op s' o.1) depth

/-- A named trace and why it matters. -/
structure Trace where
  /-- Its name in the vectors. -/
  name : String
  /-- Why it matters. -/
  why : String
  /-- Its origin. -/
  origin : List Path
  /-- Its operations. -/
  ops : List Op

/-- A mutant and its traces. -/
structure Mutant where
  /-- Its name. -/
  name : String
  /-- The safeguard switched off. -/
  safeguard : String
  /-- The configuration. -/
  cfg : Config
  /-- The shortest trace the search should find; a theorem checks it. -/
  shortest : Trace
  /-- Further traces it fails, each checked by a theorem. -/
  more : List Trace

/-- The three mutants. -/
def mutants : List Mutant := [
  { name := "keep-entries-of-dropped", cfg := keepEntriesOfDropped,
    safeguard := "the reopen sweep deletes the entries recorded in a directory it drops",
    shortest := ⟨"keep-entries-of-dropped", "Without the safeguard, reopen drops the removed a but keeps the entry a/a recorded in it, and the next snapshot's build fails. The fixed journal drops both.", [], shortestOne⟩,
    more := [
      ⟨"removed-subtree-with-recorded-removal", "The dropped directory a still records the removal of a/a.", [], issueOne⟩,
      ⟨"orphan-binding", "Without the safeguard, reopen leaves the numbered entry b of the dropped a, b having moved to the root. The fixed repair deletes it.", originAB, orphanBinding⟩] },
  { name := "drop-held-ancestors", cfg := dropHeldAncestors,
    safeguard := "the fold drops whole detached trees and keeps a kept directory's entries",
    shortest := ⟨"removed-parent-with-held-child", "Without the safeguard, the fold drops the removed a while a/b is held under it, so the held one's parent is missing. The fixed journal keeps both.", originAB, issueTwo⟩,
    more := [] },
  { name := "forget-removed-entries", cfg := forgetRemovedEntries,
    safeguard := "the fold keeps the recorded entries of a kept unreachable directory",
    shortest := ⟨"held-removed-directory", "Without the safeguard, the held, removed a lists a again after the snapshot. The fixed journal lists the same names before and after.", originAA, resurrection⟩,
    more := [] }]

/-- Depth of each mutant's search for its shortest trace. -/
def mutantDepth : Nat := 6
/-- Depth of the search for a mutant state the fixed reopen does not repair. -/
def recoveryDepth : Nat := 5

/-- Origins of the bounded check of the reference. -/
def referenceOrigins : List (List Path) := [[], originAB]

/-- A pseudo-random step (a linear congruential generator). -/
def lcg (x : Nat) : Nat := (x * 1103515245 + 12345) % 2147483648

/-- An element chosen by `x`. -/
def pick {α} [Inhabited α] (xs : List α) (x : Nat) : α := (xs[(x / 65536) % xs.length]?).getD default

/-- The next operation of a walk over names `a` to `c`, at most three deep,
with handles `0` and `1`. -/
def walkOp (origin : List Path) (s : State) (x : Nat) : Op × Nat :=
  let x1 := lcg x
  let x2 := lcg x1
  let x3 := lcg x2
  let x4 := lcg x3
  let existing := committed origin s
  let parents := [] :: existing.filter (·.length < 3)
  let name := (x3 / 65536) % 3
  let new := pick parents x2 ++ [name]
  let old := if existing.isEmpty then new else pick existing x2
  let handles := s.held.map (·.1)
  let free := [0, 1].filter (!handles.contains ·)
  let listed (h : Nat) : Name :=
    match (s.held.find? (·.1 == h)).map (s.names ·.2) with
    | some (n :: ns) => pick (n :: ns) x3
    | _ => name
  let op := match (x1 / 65536) % 20 with
    | 0 | 1 | 2 | 3 => Op.mkdir new
    | 4 | 5 => .rmdir old
    | 6 | 7 => .rename old (pick parents x4 ++ [(x4 / 65536 / 7) % 3])
    | 8 | 9 => .remove old
    | 10 | 11 =>
      match free with
      | h :: _ => .hold old h
      | [] => .release (pick handles x3)
    | 12 => if handles.isEmpty then .hold old 0 else .release (pick handles x3)
    | 13 | 14 => if handles.isEmpty then .mkdir new else .mkdirIn (pick handles x2) name
    | 15 | 16 =>
      if handles.isEmpty then .rmdir old else .rmdirIn (pick handles x2) (listed (pick handles x2))
    | 17 | 18 => .snapshot
    | _ => .reopen
  (op, x4)

/-- A walk of `steps` operations from `seed`. -/
def walk (origin : List Path) (seed : Nat) : Nat → List Op :=
  go (init origin) seed
where
  go (s : State) (x : Nat) : Nat → List Op
    | 0 => []
    | k + 1 =>
      let (op, x') := walkOp origin s x
      op :: go (step reference origin s op).1 x' k

/-- The walks: name, origin, seed and length. -/
def walks : List (String × List Path × Nat × Nat) := [
  ("walk-1", originAB, 1, 36), ("walk-2", [[0], [0, 0], [1]], 2, 36), ("walk-3", [], 11, 30),
  ("walk-4", [[0], [0, 1], [0, 1, 2], [1]], 7, 40)]

/-- The search results as JSON. -/
def foundJson (r : Found Op) : List (String × Json) :=
  [("depth", .num r.depth), ("states", .num r.states), ("exhausted", .bool r.exhausted)]

/-- The vectors; `depth` bounds the search of the reference. -/
def document (depth : Nat) : Json :=
  let traceOf (t : Trace) := traceJson t.name t.why t.origin t.ops
  .obj [
    ("bounds", .obj [
      ("names", .num searchNames), ("pathDepth", .num searchDepth), ("handles", .num 1),
      ("maxInodes", .num maxInodes),
      ("reference", .arr (referenceOrigins.map fun o =>
        let r := bounded reference o (breaks o) depth
        .obj ([("origin", pathsJson o)] ++ foundJson r ++ [("violation", .bool r.trace.isSome)]))),
      ("mutants", .arr (mutants.map fun m =>
        let r := bounded m.cfg m.shortest.origin (breaks m.shortest.origin) mutantDepth
        let name := if r.trace == some m.shortest.ops then m.shortest.name else "unexpected"
        .obj [("mutant", .str m.name), ("safeguard", .str m.safeguard),
          ("origin", pathsJson m.shortest.origin), ("trace", .str name),
          ("length", .num (r.trace.getD []).length), ("states", .num r.states),
          ("recovery", .arr (referenceOrigins.map fun o =>
            let back := bounded m.cfg o (fun _ _ s' _ => !recovers s') recoveryDepth
            .obj ([("origin", pathsJson o)] ++ foundJson back ++
              [("violation", .bool back.trace.isSome)])))]))]),
    ("traces", .arr ((mutants.flatMap fun m => (m.shortest :: m.more).map traceOf) ++
      walks.map fun (name, origin, seed, steps) =>
        traceJson name "A deterministic walk of the fixed journal." origin (walk origin seed steps)))]

end Vectors

end CasRemovedDirs
