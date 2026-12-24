# Covalence storage models

These Lean models describe contracts for Covalence's content-addressed store
(CAS), which names bytes by a [content identifier (CID)](https://dasl.ing/cid.html),
and its filesystem, workspace and indexing layers. Most models use abstract
keys and state transitions. The checked-range model parses wire bytes and
computes unkeyed [BLAKE3](https://github.com/BLAKE3-team/BLAKE3-specs).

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
| Checked byte ranges and authenticated extent | `RangeWire` relates Bao and Iroh proofs to the committed interval and right edge, with a concrete collision witness for a conflicting release. Rust checks the [conformance vectors](vectors/range-wire.json) against production proof encoders and the checked view. |
| Workspace snapshots and recovery | `SnapshotLaws` proves receipt identity and retry behavior. `SnapshotOverlay` relates origin and previous bases to the committed tree. `snapshot.json` checks 11 predicates to depth 10. `DualCursor` models acknowledgement across the two cursors. `RemovedDirectories` checks reclamation and reopen repair, including held directories. Rust replays the directory traces, with reference walks to depth 6 and repair checks to depth 5. |
| Mounts | `InodeLifecycle` models lookup and open counts and generation-safe reuse. `InodeTimes` covers monotone times and metadata observation. `MountCache` proves that a sound cache agrees with a checked miss. `RevocationDelivery`, `KernelLease`, `DirectoryLinks`, `DirectoryCookies`, `WorkerModes`, `BrokerReplay`, `MountedFork` and `VfsReplay` describe release, inode, directory and fork boundaries. |
| Object index and detached publication | `ObjectIndex`, `BoardContract`, `ArenaPublication`, `ArenaGroupCommit`, `ArenaRetention` and `ArenaMerge` describe bindings, publication, group reservation, retention and merges. |
| References, projections and proofs | `RefLaws` models atomic generation-token checks per name. The [`Refs` contract](../../crates/cas/refs/README.md) follows it for one name at a time. `GitFileFilter`, `HistoryText`, `HistoryInput`, `HistoryParts` and `WikiCatalogue` model projection contracts. `ProverArena` models checked input and isolated proof sessions. |
| OCI v1 | `OciPlatform` checks exact platform selection and skips attestations. `OciLayers` models whiteouts, byte-based path normalization, DiffIDs and ChainIDs. `OciRosetta` models checked blob identity, algorithm-tagged digests, first-digest reverse lookup and tags. `OciRecipe` relates direct recipe application to layer replay and requires valid names without the `.wh.` prefix. Rust replays all four generated vector suites. [Invariants and model limits](../../formal/SPEC-DELTA.md) |
| Append-log recovery | `AppendLog` models a serial append and recovery over a committed prefix. The [recovery notes](APPEND-RECOVERY.md) describe the retired experiment and its recovery model. |

## Checked-range vectors

The [Bao](https://github.com/oconnor663/bao) combined encoding stores chunks
inline. Its outboard encoding stores the same parent pairs with the chunks
supplied separately. A slice stores only the paths and chunks needed for a
query. [Iroh bao-tree](https://github.com/n0-computer/bao-tree) can send an
entire selected subtree of up to 16 BLAKE3 chunks as raw bytes. The verifier
expands it with the same chunk counters and tree splits.

The size header fixes the claimed traversal shape. An interior slice needs
an independent right-edge opening. Only the opened final chunk establishes
the exact length, including whether the request ends at EOF. The four
refinement theorems prove this property or locate a BLAKE3 collision on a
path from the actual input. The false-header theorem uses the absence of
such a collision on that input as an explicit premise.

The Rust conformance test reproduces the vectors with the pinned official
Bao and bao-tree encoders, checks their wire fingerprints, and compares the
released bytes and extent with a verified whole-object read. The proofs
apply to the Lean definitions. The vectors exercise the correspondence
with the Rust implementation.

## Revocation and data reply errors

`RevocationDelivery` checks the live grant after preparing bytes and before
releasing a data reply. A denied reply returns `EACCES`. A syscall can return
a prefix from earlier replies if a later request fails. An authorized reply
can reach the kernel before revocation even if the syscall returns afterward.

`KernelPath` models direct requests returning the reply's errno. For failed
page-cache fills, Linux 6.19 through 7.3.5 reports `EIO`. The
[revocation vectors](vectors/revocation-delivery.json) exercise the reply
and syscall boundaries.

## Dual-cursor replay

`vectors/dual-cursor.json` gives the operation, outcome and projected durable
state for four traces of a fresh workspace. `finalize` and `retry` address
the authority without moving the local cursor. `ack` commits a known receipt
to the local journal. These traces treat writes as synced across reopening.
The snapshot model separately explores unsynced writes, expiry and rollback.

Run `prototypes/cas-provider-laws/replay/workspace_vectors/run.sh` from the
repository root. The driver kills and reopens a worker using the SQLite
workspace API, simulates authority replies and checks both delta bases.
