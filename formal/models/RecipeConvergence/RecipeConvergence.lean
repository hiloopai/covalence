import Std

/-!
# OCI recipe convergence

Paths are slash-separated strings. Filesystems have one entry per path, with
explicit directories. Layers erase lower entries before installing any
members; an opaque marker retains its directory. The subset models regular
files, directories and symlinks, the x1 owner, mode and time, and an implicit
root. It assumes valid paths and parent directories in the final projection.

Archives model logical PAX members and the two-block trailer. Byte fields,
hardlinks, extended attributes, binary tar framing and rejection of malformed
archives are checked in Rust. Hashing and file chunking are parameters. Only
the implications that need injectivity assume it.
-/

namespace RecipeConvergence

inductive Kind where
  | file (bytes : List UInt8)
  | directory
  | symlink (target : String)
  deriving DecidableEq, Repr

structure Member where
  path : String
  kind : Kind
  mode : Nat := 0o644
  uid : Nat := 0
  gid : Nat := 0
  seconds : Int := 0
  nanos : Nat := 0
  deriving DecidableEq, Repr

abbrev Fs := List Member

def consistent (xs : Fs) : Prop :=
  ∀ a ∈ xs, ∀ b ∈ xs, a.path = b.path → a = b

def byPath (a b : Member) : Bool := decide (a.path ≤ b.path)

def project (xs : Fs) : Fs := xs.mergeSort byPath

theorem project_order (xs : Fs) : (project xs).Pairwise (fun a b => byPath a b) := by
  apply List.pairwise_mergeSort
  · intro a b c ab bc
    simpa [byPath] using Std.le_trans (of_decide_eq_true ab) (of_decide_eq_true bc)
  · intro a b
    simp only [byPath, Bool.or_eq_true, decide_eq_true_eq]
    exact Std.le_total (a := a.path) (b := b.path)

theorem project_perm (xs : Fs) : (project xs).Perm xs :=
  List.mergeSort_perm _ _

theorem project_independent {a b : Fs} (valid : consistent a) (same : a.Perm b) :
    project a = project b := by
  apply List.Perm.eq_of_pairwise (le := fun a b => byPath a b)
  · intro x y hx hy xy yx
    apply valid x ((project_perm a).subset hx) y (same.symm.subset ((project_perm b).subset hy))
    exact Std.le_antisymm (of_decide_eq_true xy) (of_decide_eq_true yx)
  · exact project_order a
  · exact project_order b
  · exact (project_perm a).trans (same.trans (project_perm b).symm)

def clamp (epoch : Nat) (member : Member) : Member :=
  if member.seconds > (epoch : Int) || (member.seconds == (epoch : Int) && member.nanos != 0)
  then { member with seconds := epoch, nanos := 0 }
  else member

@[simp] theorem clamp_path (epoch : Nat) (member : Member) :
    (clamp epoch member).path = member.path := by
  simp only [clamp]
  split <;> rfl

@[simp] theorem clamp_twice (epoch : Nat) (member : Member) :
    clamp epoch (clamp epoch member) = clamp epoch member := by
  unfold clamp at *
  split <;> rename_i h
  · simp
  · simp

theorem clamp_consistent {xs : Fs} (valid : consistent xs) (epoch : Nat) :
    consistent (xs.map (clamp epoch)) := by
  intro a ha b hb equal
  obtain ⟨x, hx, rfl⟩ := List.mem_map.mp ha
  obtain ⟨y, hy, rfl⟩ := List.mem_map.mp hb
  have h : x = y := valid x hx y hy (by simpa using equal)
  rw [h]

def normalise (epoch : Nat) (xs : Fs) : Fs :=
  project (xs.map (clamp epoch))

structure Archive where
  members : List Member
  zeroBlocks : Nat
  deriving DecidableEq, Repr

def encodeCanonical (epoch : Nat) (xs : Fs) : Archive :=
  ⟨normalise epoch xs, 2⟩

def parse (archive : Archive) : Option Fs :=
  if archive.zeroBlocks = 2 ∧ archive.members.Pairwise (fun a b => byPath a b)
  then some archive.members
  else none

theorem parse_encode_canonical (epoch : Nat) (xs : Fs) :
    parse (encodeCanonical epoch xs) = some (normalise epoch xs) := by
  simp [parse, encodeCanonical, normalise, project_order]

theorem canonical_input_order {a b : Fs} (epoch : Nat)
    (valid : consistent a) (same : a.Perm b) : encodeCanonical epoch a = encodeCanonical epoch b := by
  have h := project_independent (clamp_consistent valid epoch) (same.map (clamp epoch))
  simp [encodeCanonical, normalise, h]

theorem canonical_of_same_normalisation {a b : Fs} (epoch : Nat)
    (same : normalise epoch a = normalise epoch b) :
    encodeCanonical epoch a = encodeCanonical epoch b := by
  simp [encodeCanonical, same]

inductive Erasure where
  | whiteout (path : String)
  | opaque (path : String)
  deriving DecidableEq, Repr

structure Layer where
  erase : List Erasure := []
  put : List Member := []
  deriving DecidableEq, Repr

def beneath (parent path : String) : Bool :=
  if parent.isEmpty then !path.isEmpty else (parent ++ "/").isPrefixOf path

def erased (path : String) : Erasure → Bool
  | .whiteout target => path == target || beneath target path
  | .opaque dir => beneath dir path

def Kind.isDirectory : Kind → Bool
  | .directory => true
  | _ => false

def write (xs : Fs) (member : Member) : Fs :=
  member :: xs.filter (fun old =>
    old.path != member.path && (member.kind.isDirectory || !beneath member.path old.path))

def applyLayer (xs : Fs) (layer : Layer) : Fs :=
  layer.put.foldl write (xs.filter (fun member => !layer.erase.any (erased member.path)))

def applyLayers (layers : List Layer) : Fs :=
  layers.foldl applyLayer []

theorem write_consistent {xs : Fs} (valid : consistent xs) (member : Member) :
    consistent (write xs member) := by
  intro a ha b hb paths
  simp only [write, List.mem_cons, List.mem_filter, Bool.and_eq_true, bne_iff_ne] at ha hb
  rcases ha with rfl | ⟨ha, hna, _⟩ <;> rcases hb with rfl | ⟨hb, hnb, _⟩
  · rfl
  · exact False.elim (hnb paths.symm)
  · exact False.elim (hna paths)
  · exact valid a ha b hb paths

theorem applyLayer_consistent {xs : Fs} (valid : consistent xs) (layer : Layer) :
    consistent (applyLayer xs layer) := by
  unfold applyLayer
  apply List.foldlRecOn (motive := fun acc => consistent acc)
  · intro a ha b hb same
    exact valid a (List.mem_filter.mp ha).1 b (List.mem_filter.mp hb).1 same
  · intro _ valid _ _
    exact write_consistent valid _

theorem applyLayers_consistent (layers : List Layer) : consistent (applyLayers layers) := by
  unfold applyLayers
  apply List.foldlRecOn (motive := fun acc => consistent acc)
  · simp [consistent]
  · intro _ valid _ _
    exact applyLayer_consistent valid _

/-- Filesystem equality compares the path-to-entry bindings, ignoring order. -/
def sameFilesystem (a b : Fs) : Prop := a.Perm b

theorem layer_split_independent {a b : List Layer}
    (same : sameFilesystem (applyLayers a) (applyLayers b)) :
    project (applyLayers a) = project (applyLayers b) :=
  project_independent (applyLayers_consistent a) same

def root (hash : Fs → Nat) (fs : Fs) : Nat :=
  hash (project fs)

theorem merkle_deterministic (hash : Fs → Nat) {a b : Fs}
    (valid : consistent a) (same : sameFilesystem a b) : root hash a = root hash b := by
  simp [root, project_independent valid same]

theorem equal_roots_iff (hash : Fs → Nat)
    (collisionFree : ∀ x y, hash x = hash y → x = y)
    {a b : Fs} (valid : consistent a) :
    root hash a = root hash b ↔ sameFilesystem a b := by
  constructor
  · intro equal
    have h := collisionFree _ _ equal
    exact (project_perm a).symm.trans ((List.Perm.of_eq h).trans (project_perm b))
  · exact merkle_deterministic hash valid

def fileBlocks (chunk : List UInt8 → List (List UInt8))
    (hash : List UInt8 → Nat) (bytes : List UInt8) : List Nat :=
  (chunk bytes).map hash

theorem identical_files_share_blocks (chunk : List UInt8 → List (List UInt8))
    (hash : List UInt8 → Nat) {a b : List UInt8} (bytesEqual : a = b) :
    fileBlocks chunk hash a = fileBlocks chunk hash b := by
  rw [bytesEqual]

structure Launch where
  entrypoint : Option (List String) := none
  cmd : Option (List String) := none
  env : Option (List String) := none
  workingDir : Option String := none
  user : Option String := none
  exposedPorts : Option (List String) := none
  labels : Option (List (String × String)) := none
  stopSignal : Option String := none
  deriving DecidableEq, Repr

structure OciConfig where
  platform : String
  launch : Launch
  created : Option String := none
  history : List String := []
  author : Option String := none
  diffIds : List Nat := []
  deriving DecidableEq, Repr

structure RunnableDescriptor where
  rootfsRoot : Nat
  platform : String
  launch : Launch
  deriving DecidableEq, Repr

def descriptor (root : Nat) (cfg : OciConfig) : RunnableDescriptor :=
  ⟨root, cfg.platform, cfg.launch⟩

def toOciConfig (desc : RunnableDescriptor) : OciConfig :=
  { platform := desc.platform, launch := desc.launch }

theorem translation_identity (root : Nat) (cfg : OciConfig) :
    (toOciConfig (descriptor root cfg)).platform = cfg.platform ∧
    (toOciConfig (descriptor root cfg)).launch = cfg.launch := by
  exact ⟨rfl, rfl⟩

def runnableIdentity (hash : RunnableDescriptor → Nat) (desc : RunnableDescriptor) : Nat :=
  hash desc

def firstConfig : OciConfig :=
  { platform := "linux/amd64", launch := { entrypoint := some ["/first"] } }

def secondConfig : OciConfig :=
  { platform := "linux/amd64", launch := { entrypoint := some ["/second"] } }

theorem rootfs_equal_not_runnable_equal (hash : RunnableDescriptor → Nat)
    (collisionFree : ∀ x y, hash x = hash y → x = y) (root : Nat) :
    let a := descriptor root firstConfig
    let b := descriptor root secondConfig
    a.rootfsRoot = b.rootfsRoot ∧ runnableIdentity hash a ≠ runnableIdentity hash b := by
  constructor
  · rfl
  · intro equal
    have h := congrArg (fun d : RunnableDescriptor => d.launch.entrypoint) (collisionFree _ _ equal)
    simp [descriptor, firstConfig, secondConfig] at h

end RecipeConvergence
