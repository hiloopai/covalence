# E6 handoff

## Invocation boundary

E6 resolves a pinned analyzer descriptor with
`e6_iface::CasAnalyzerRegistry::resolve`. The descriptor binds a module CID
and its `FuelProfile`. A job pins the registry and execution policy with
its artifact tree. Keep the registry stable for the lifetime of a Salsa
database and a durable memo root.

E5 links core Wasm imports under `covalence_cas`. The component adapter
maps that contract to the `covalence:cas` WIT interface:

| Core Wasm operation | Component adapter |
| --- | --- |
| `input_len`, `input_read` | Preopen the pinned primary input and delegate length and reads to its resource. |
| `blob_open` | Decode the CID and call `RangeVerifiedBlobSource::open`. Return an invocation-scoped WIT blob resource backed by a `WitCasBlobHandle`. |
| `blob_len`, `blob_read` | Check resource ownership and delegate to the verified length or exact range. Release resources at invocation end. |
| `emit_output` | Return the analyzer’s canonical bytes through the component result and apply the same byte bound before publication. |

Record a secondary CID on first successful open and retain it across
reads of that resource. Map missing and corrupt results to separate WIT
errors and preserve the first CAS failure for the run outcome. The
resource holds a verified backing reference. Core Wasm copies bytes into
linear memory. A component resource can avoid transferring or reopening
the whole object when the guest requests one range.

## Dependencies and adapters

- **A2** supplies the synced CAS contracts and arena formats. Attach the
  registry and memo checkpoint publisher to that CAS. Scope the root to
  analyzer and execution-policy versions, publish it atomically, and retain
  the Prolly nodes and memo closure addressed by it.
- **E2** supplies pinned Silmaril checker modules, dense 1-based syntax
  arenas and CAS trace archives. Register those modules by CID. Treat the
  primary input as a pinned arena request and open imported arenas and
  certificates as secondary resources. Bind each memo to the admitted
  checker version through its module CID and keep admission outside the
  runtime’s blob lookup.
- **A4** supplies the read-only SQLite CAS VFS. Adapt its file descriptor
  to a `WitCasBlobHandle` for a pinned SQLite CID. Have SQLite request exact
  page ranges and bind every returned range to the same CID and length.
- **C3** supplies R2 bytes and proofs. An implementation of
  `RangeVerifiedBlobSource` should verify extent and range proofs before
  serving bytes through the A4 adapter. Reuse a verified resource across
  page reads and map unavailable and invalid ranges to distinct failures.
- **D2** supplies the graph projection pattern in `ObjectIndex`. Publish
  graph bytes in CAS first, then use source-tree and graph CIDs in the
  `relations` projection and its `AssemblyProfile`. Keep an indexing retry
  idempotent for the same immutable graph CIDs.

## Tree runner and graph records

`TaskGraphRunner::run_tree(TreeCid)` returns a `TaskGraphStatus` with the
original tree CID and two result CIDs. For a fixed runner configuration,
the graph bytes are deterministic. E6 owns the proposed v1 records below.
Encode both as canonical DRISL, use BLAKE3 CIDs and identify fields that
reference other blocks with DRISL links.

| Schema | Fields |
| --- | --- |
| `vc.cov.sqlite.callgraph.v1` | `$type`, `tree` (input tree link), `assembly` (AssemblyProfile link), `sqlite` (SQLite snapshot link), `functions` (Prolly root link keyed by artifact identity and function offset). |
| `vc.cov.sqlite.taskgraph.v1` | `$type`, `tree` (input tree link), `assembly` (AssemblyProfile link), `callgraph` (call graph link), `tasks` (Prolly root link keyed by canonical task identity). |

Key per-artifact queries by stable Prolly path and immutable input CID.
Extract ELF functions and IR as child tasks. Save outputs, witnesses and
validation records before projecting the graph. Task rows carry a status
and the links available for that status, including output, witness, and
validation evidence when produced. Keep validation layer results separately
addressable so consumers can inspect the evidence for Wasm execution, SMT
translation and solver verdicts. This prototype supplies the interfaces and
E5 summary record. E6 supplies ELF extraction, the SQLite snapshot format,
task and function row formats, the WIT world, proof validation and the
ObjectIndex adapter.

## E3 and E5

Use E3's exported Milawa corpus slices as data inputs across the corpus
license boundary. Convert event references into dense local `u32` offsets
plus foreign CID links, and pin each world checkpoint in Prolly. An
admitted Milawa or Jitawa micro-checker can walk a local arena and open
foreign arenas through the scoped resource. The witness records the
out-of-arena blobs needed to replay each check. Modified checkpoint or
arena CIDs invalidate the affected inputs, while unchanged stable handles
retain their cached results. Checker epoch promotion remains a separate
certified operation. The S-expression guest is a syntax fixture.
