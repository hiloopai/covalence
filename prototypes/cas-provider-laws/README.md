# Covalence storage models

These Lean models describe contracts for Covalence's content-addressed store
(CAS), which names bytes by a [content identifier (CID)](https://dasl.ing/cid.html),
and its filesystem, workspace and indexing layers. The models use abstract
keys and state transitions. Encodings, hash implementations and database and
kernel behavior are checked separately.

Run `formal/lean-models.sh` from the repository root with the toolchain from
`lean-toolchain` on `PATH`. The check builds the models with warnings as errors,
audits theorem axioms and compares the checked-in JSON with the generator.
From this directory, regenerate a vector with:

```sh
lake exe cas-vectors dual-cursor > vectors/dual-cursor.json
```

## Coverage

| Subsystem | Models and checks |
| --- | --- |
| Filesystem trees and storage | `FsDeltaLaws` and `TreeLaws` prove canonical edit replay and its correspondence to path observations. `StoreLaws` proves checked replay given admitted roots and a sound resolver. `TreeApi` models copy and restore boundaries. |
| Checked providers and export | `MirroredProvider` proves miss-only fallback, terminal errors, associativity for stable authorization and verification under the original scope. `CheckedExport` models admission and bounded traversal. `OrderedRead` proves ordered release of verified payloads up to corruption or expiry. |
| Workspace snapshots and recovery | `SnapshotLaws` proves receipt identity and retry behavior. `SnapshotOverlay` relates origin and previous bases to the committed tree. `snapshot.json` checks 11 predicates to depth 10. `DualCursor` models acknowledgement across the two cursors. `RemovedDirectories` checks reclamation and reopen repair, including held directories. Rust replays the directory traces, with reference walks to depth 6 and repair checks to depth 5. |
| Mounts | `InodeLifecycle` models lookup and open counts and generation-safe reuse. `InodeTimes` covers monotone times and metadata observation. `MountCache` proves that a sound cache agrees with a checked miss. `RevocationDelivery`, `KernelLease`, `DirectoryLinks`, `DirectoryCookies`, `WorkerModes`, `BrokerReplay`, `MountedFork` and `VfsReplay` describe release, inode, directory and fork boundaries. |
| Object index and detached publication | `ObjectIndex`, `BoardContract`, `ArenaPublication`, `ArenaGroupCommit`, `ArenaRetention` and `ArenaMerge` describe bindings, publication, group reservation, retention and merges. |
| References, projections and proofs | `RefLaws` models atomic generation-token checks per name. `GitFileFilter`, `HistoryText`, `HistoryInput`, `HistoryParts` and `WikiCatalogue` model projection contracts. `ProverArena` models checked input and isolated proof sessions. |
| OCI v1 | `OciPlatform` checks exact platform selection and skips attestations. `OciLayers` models whiteouts, path normalization, DiffIDs and ChainIDs. `OciRosetta` models checked blob identity and tags. `OciRecipe` relates direct recipe application to layer replay. Rust replays all four generated vector suites. [Invariants and model limits](../../formal/SPEC-DELTA.md) |
| Append-log experiment | `AppendLog` models a serial append and recovery over a committed prefix. The [recovery notes](APPEND-RECOVERY.md) describe its link to the local experiment. |

## Dual-cursor replay

`vectors/dual-cursor.json` gives the operation, outcome and projected durable
state for four traces of a fresh workspace. `finalize` and `retry` address
the authority without moving the local cursor. `ack` commits a known receipt
to the local journal. These traces treat writes as synced across reopening.
The snapshot model separately explores unsynced writes, expiry and rollback.

Run `prototypes/cas-provider-laws/replay/workspace_vectors/run.sh` from the
repository root. The driver kills and reopens a worker using the SQLite
workspace API, simulates authority replies and checks both delta bases.
