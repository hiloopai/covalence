import CheckedExport
import RangeWire
import Reclamation
import MirroredProvider
import DrislAdmission
import ObjectIndex
import BoardContract
import ArenaPublication
import ArenaGroupCommit
import ArenaRetention
import ArenaMerge
import WikiCatalogue
import ProverArena
import Lean
import TreeApi
import GitFileFilter
import OrderedRead
import SnapshotLaws
import SnapshotOverlay
import DualCursor
import BrokerReplay
import RefLaws
import StoreLaws
import AppendLog
import MountedFork
import VfsReplay
import InodeLifecycle
import MountCache
import CacheCompaction
import KernelLease
import InodeTimes
import WorkerModes
import HeadPermit
import HistoryText
import HistoryInput
import HistoryParts
import RevocationDelivery
import RemovedDirectories
import DirectoryLinks
import OciPlatform
import OciLayers
import OciRosetta
import OciRecipe

/-!
# Axiom audit

Building this file fails if any theorem of the models depends on an axiom
other than Lean's three standard ones (`propext`, `Classical.choice`,
`Quot.sound`). In particular it fails on `sorry` and on `native_decide`.
-/

open Lean Elab Command in
/-- `#assert_standard_axioms Ns` checks every theorem whose name starts with
`Ns` and reports how many it checked. -/
elab "#assert_standard_axioms " ns:ident : command => do
  let env ← getEnv
  let allowed : List Name := [``propext, ``Classical.choice, ``Quot.sound]
  let mut checked : Nat := 0
  let mut used : List Name := []
  for (name, info) in env.constants.toList do
    if ns.getId.isPrefixOf name && !name.isInternal then
      if let .thmInfo _ := info then
        let axioms ← liftCoreM (collectAxioms name)
        for a in axioms do
          unless allowed.contains a do
            throwError "{name} depends on the axiom {a}"
          unless used.contains a do
            used := a :: used
        checked := checked + 1
  if checked == 0 then
    throwError "no theorem found in namespace {ns.getId}"
  logInfo m!"{ns.getId}: {checked} theorems, axioms used: {used.reverse}"

#assert_standard_axioms CheckedExport
#assert_standard_axioms RangeBlake3
#assert_standard_axioms RangeProof
#assert_standard_axioms RangeWire
#assert_standard_axioms Reclamation
#assert_standard_axioms MirroredProvider
#assert_standard_axioms DrislAdmission
#assert_standard_axioms CacheCompaction
#assert_standard_axioms OrderedRead
#assert_standard_axioms BrokerReplay
#assert_standard_axioms CasInode
#assert_standard_axioms MountCache
#assert_standard_axioms KernelLease
#assert_standard_axioms CasInodeTimes
#assert_standard_axioms WorkerModes
#assert_standard_axioms HeadPermit
#assert_standard_axioms HistoryText
#assert_standard_axioms HistoryInput
#assert_standard_axioms HistoryParts
#assert_standard_axioms CasSnapshot
#assert_standard_axioms CasDualCursor
#assert_standard_axioms RefLaws
#assert_standard_axioms ScopedObjectIndex
#assert_standard_axioms BoardContract
#assert_standard_axioms ArenaPublication
#assert_standard_axioms ArenaGroupCommit
#assert_standard_axioms ArenaRetention
#assert_standard_axioms ArenaMerge
#assert_standard_axioms WikiCatalogue
#assert_standard_axioms ProverArena
#assert_standard_axioms FsDelta
#assert_standard_axioms CasFs.TreeLaws
#assert_standard_axioms CasFs.StoreLaws
#assert_standard_axioms AppendLog
#assert_standard_axioms MountedFork
#assert_standard_axioms VfsReplay
#assert_standard_axioms VfsRestore
#assert_standard_axioms RevocationDelivery
#assert_standard_axioms TreeApi
#assert_standard_axioms GitFileFilter
#assert_standard_axioms CasRemovedDirs
#assert_standard_axioms DirectoryLinks
#assert_standard_axioms OciPlatform
#assert_standard_axioms OciLayers
#assert_standard_axioms OciRosetta
#assert_standard_axioms OciRecipe
