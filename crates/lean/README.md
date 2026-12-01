# Covalence Lean

Experimental Lean artifact, dependency graph and checker APIs.

A CAS is a content-addressed store. A CID is a content identifier for bytes;
[DASL](https://dasl.ing/) supplies the value model and DRISL binary encoding used
for linked export graphs and cache manifests.

- [`olean`](olean/README.md): object-file envelopes, disk/blob/CAS access, and
  a semantic reader for the tested Lean 4.35.0-rc4 layout.
- [`export`](export/README.md): Lean-NDJSON events, dependency extraction and
  portable linked export graphs with checked reconstruction.
- [`check`](check/README.md): explicit checker policies and outcomes, with a
  process-isolated nanoda backend and a trait for other implementations.
- `source`: approximate headers/outlines, storage-independent source catalogs,
  and an extensible syntax-tree interface (no Lean parser bridge yet).
- [`emit`](emit/README.md): a bounded Lean renderer for structured modules.
- [`proof IR`](../proof/ir/README.md): source construction and replaceable backends.
- [`proof inspection`](../proof/inspect/README.md): provider-owned unit/symbol keys
  and dependency observations shared across prover adapters.
- [`graph`](GRAPH.md): the Makwana-style graph stack, CLI, viewer and Python API.
- [`project`](project/README.md): Silmaril-compatible audits and statement locks.
- [`translate` and compatibility tools](PORT.md): imported language-to-Lean
  compilers, source drivers, provenance and integration limits.

The umbrella re-exports `olean`, `export`, `check`, `source` and `emit`. Graph and project
crates are separate dependencies so callers can choose their storage and UI.

Read [the checker investigation and distributed design](CHECKING.md) for nanoda,
format boundaries, `.olean` event generation and distributed checking. See
[Lean compilation and Lake caching](olean/LEAN.md) for historical object formats,
artifact families, practical workflow advice and the distributed build design.

See [API boundaries and custom syntax](ARCHITECTURE.md) for source construction,
parser extensions, discovery, and the remaining migration work.
