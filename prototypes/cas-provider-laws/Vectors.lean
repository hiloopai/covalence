import CheckedExport
import RangeWire
import ObjectIndex
import BoardContract
import ArenaPublication
import ArenaGroupCommit
import ArenaRetention
import ArenaMerge
import WikiCatalogue
import ProverArena
import SnapshotVectors
import HistoryText
import HistoryInput
import HistoryParts
import BrokerReplay
import DualCursorVectors
import RevocationDelivery
import OrderedReadVectors
import AppendLog
import VfsVectors
import InodeLifecycle
import MountCache
import CacheCompaction
import KernelLease
import InodeTimes
import WorkerModes
import HeadPermit
import TreeApi
import GitFileFilter
import RemovedDirectories
import DirectoryLinks
import OciPlatform
import OciLayers
import OciRosetta
import OciRecipe
import DrislAdmission

/-!
# Vector generator

`lake exe cas-vectors <model>` prints the JSON vectors of one model on standard
output; the files under `vectors/` are this output, checked in. An optional
second argument overrides the depth of the bounded check of the reference
protocol. `--list` prints the models whose output is in `vectors/`.
`drisl-admission` writes JSON lines for the DASL crate's test fixtures.
-/

/-- Models with vectors, and the search depth of each reference check. -/
def models : List (String × (Nat → ModelCheck.Json) × Nat) :=
  [("object-index", ScopedObjectIndex.document, 0), ("board-contract", BoardContract.document, 0), ("arena-publication", ArenaPublication.document, 0),
   ("arena-group-commit", ArenaGroupCommit.document, 0),
   ("arena-group-commit-reopened", ArenaGroupCommit.Stored.document, 0),
   ("arena-merge", ArenaMerge.document, 0),
   ("arena-retention", ArenaRetention.document, 0),
   ("wiki-catalogue", WikiCatalogue.document, 0),
   ("prover-arena", ProverArena.document, 0),
   ("checked-export", CheckedExport.document, 0), ("range-wire", RangeWire.document, 0),
   ("snapshot", CasSnapshot.Vectors.document, 10), ("dual-cursor", CasDualCursor.Vectors.document, 0),
   ("ordered-read", OrderedRead.Vectors.document, 0), ("history-text", HistoryText.document, 0),
   ("history-input", HistoryInput.document, 0),
   ("history-parts", HistoryParts.document, 0),
   ("append-log", AppendLog.document, 0),
   ("vfs", VfsVectors.document, 0),
   ("fork-fence", VfsReplay.forkFenceVectors, 0),
   ("broker-replay", BrokerReplay.document, 0),
   ("mount-cache", MountCache.document, 0),
   ("cache-compaction", CacheCompaction.document, 0),
   ("kernel-lease", KernelLease.document, 0),
   ("inode-lifecycle", CasInode.Vectors.document, 0),
   ("inode-times", CasInodeTimes.Vectors.document, 0),
   ("directory-links", DirectoryLinks.document, 0),
   ("worker-modes", WorkerModes.document, 0),
   ("head-permit", HeadPermit.document, 0),
   ("portable-inode-times", CasInodeTimes.Portable.document, 0),
   ("revocation-delivery", RevocationDelivery.document, 0),
   ("tree-api", TreeApi.document, 0),
   ("git-file-filter", GitFileFilter.document, 0),
   ("removed-directories", CasRemovedDirs.Vectors.document, 6),
    ("oci-platform", OciPlatform.document, 0), ("oci-layers", OciLayers.document, 0),
    ("oci-rosetta", OciRosetta.document, 0), ("oci-recipe", OciRecipe.document, 0)]

/-- Print the vectors of the model named on the command line. -/
def main (args : List String) : IO UInt32 := do
  match args with
  | ["--list"] =>
    for (name, _, _) in models do
      IO.println name
    return 0
  | ["drisl-admission"] =>
    for vector in DrislAdmission.vectors do
      IO.println vector.compact
    return 0
  | [name] =>
    match models.find? (·.1 == name) with
    | some (_, document, depth) => IO.println (document depth).pretty; return 0
    | none => IO.eprintln s!"unknown model: {name}"; return 2
  | [name, depth] =>
    match models.find? (·.1 == name), depth.toNat? with
    | some (_, document, _), some d => IO.println (document d).pretty; return 0
    | _, _ => IO.eprintln s!"unknown model or bad depth: {name} {depth}"; return 2
  | _ =>
    IO.eprintln "usage: cas-vectors --list | <model> [depth]"
    return 2
