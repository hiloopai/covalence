# Lean compilation, object files, and content-addressed builds

This investigation compares upstream Lean **4.0.0, 4.10.0, 4.19.0, and
4.35.0-rc4**. These are pinned samples, not a complete release-by-release
compatibility matrix. It also contrasts Lean 3.51.1. The modern workflow below
refers to 4.35.0-rc4; 4.19 differs substantially. Lean 3 has a separate
implementation and is not supported by this reader. Source links below use
release tags rather than `master`.

## What is actually in an object file?

A `.olean` is the persisted contribution of a compiled Lean module to the
Lean environment. It is not source text, a native object file, or a portable
proof interchange format. It contains a compacted graph of Lean runtime
objects. Sharing is preserved and structurally equal objects can be shared
by the compactor. Logical pointers are based on a deterministic preferred
mapping address derived from the module name. The loader tries memory mapping
and otherwise performs relocation. A file's base address is not its identity.

In [4.19's `ModuleData`](https://github.com/leanprover/lean4/blob/v4.19.0/src/Lean/Environment.lean),
the root contains:

- Direct imports, with module names and a runtime-only flag.
- Constant names and `ConstantInfo` declarations: axioms, definitions,
  theorems, opaque declarations, inductive types, constructors and recursors.
  Expressions and universe levels appear within these runtime values.
- Extra generated constant names used for module ownership bookkeeping.
- Persistent environment extension entries, indexed by extension name.
  Extensions can persist information used by attributes, syntax and elaboration;
  there is no universal schema for every extension's entry type.

This is principally the current module's exported contribution, not a copy of
the complete transitive environment. Importing recursively loads dependencies
and combines declarations and persistent extension state. Ordinary transient
extension state is not automatically serialized.

In [4.35's `ModuleData` and exporters](https://github.com/leanprover/lean4/blob/v4.35.0-rc4/src/Lean/Environment.lean),
`isModule` is added, import metadata includes `importAll`, `isExported` and
`isMeta`, and extension exporters can produce different entries for three
levels. Modules using the new `module` system produce exported, server and
private parts. Definitions and metadata available at each level depend on
visibility and the extension's exporter. Do not assume the main `.olean`
contains all declarations or enough information to reconstruct its source.

The parts are compacted in order, sharing objects across earlier parts:

1. `M.olean`: exported data.
2. `M.olean.server`: additional language-server data, possibly referencing the first part.
3. `M.olean.private`: private data, possibly referencing both earlier parts.

The read functions load a prefix of this sequence with the previous regions
available. Parts are not independent standalone object graphs. Legacy modules
without the new module system still use a single module-data file. IR has its
own `.ir.sig` and `.ir` parts in this release. Keep each compiler invocation's
artifact family together; do not mix parts from different builds.

## Lean 3 is a different format

[Lean 3.51.1's module writer](https://github.com/leanprover-community/lean/blob/v3.51.1/src/library/module.cpp)
serializes a header string `oleanfile`, the Lean version, source and transitive
hashes, a 64-bit hash of the serialized body, a `uses_sorry` flag, imports, and
a body blob. That body is a sequence of keyed environment modifications ending
in `EndFile`; registered readers deserialize the individual modification types.
Declarations and inductive declarations are examples of these modifications.
This is a serialized modification stream, unlike Lean 4's compacted runtime
image. Its serializer encodes the header string too, so looking for a bare
ASCII prefix is not a Lean 3 parser. Neither reader nor cache compatibility
should be inferred from the shared `.olean` extension. Lean 3 also predates
Lake; the Lake workflow in this document concerns Lean 4.

## Envelope history and exact offsets

All integers below use the **producer's native layout**, not a declared wire
endianness. No header field records word size or byte order. Sizes shown in
parentheses assume 64-bit words.

| Observed release | Envelope | Fields before the compacted region |
| --- | --- | --- |
| 4.0.0 | Legacy, 24 bytes | 16 bytes `oleanfile!!!!!!!`, then native `size_t` base address |
| 4.10.0 | v1, 56 bytes | `olean` at 0, version byte at 5, 42-byte Git revision at 6, base address at 48 |
| 4.19.0 | v2, 88 bytes | `olean` at 0, version at 5, flags at 6, 33-byte Lean version at 7, 40-byte Git revision at 40, base address at 80 |
| 4.35.0-rc4 | v2 for ordinary modules | Same fixed envelope as the sampled 4.19 release; payload schemas have changed |
| 4.35.0-rc4 | v3 for experimental closure snapshots | Fixed envelope followed by a data size, compacted bytes, closure offsets and a library relocation table |

Sources: [`module.cpp` in 4.0](https://github.com/leanprover/lean4/blob/v4.0.0/src/library/module.cpp),
[4.10](https://github.com/leanprover/lean4/blob/v4.10.0/src/library/module.cpp),
[4.19](https://github.com/leanprover/lean4/blob/v4.19.0/src/library/module.cpp),
and [4.35](https://github.com/leanprover/lean4/blob/v4.35.0-rc4/src/library/module.cpp).

In v2, flag bit zero distinguishes GMP from Lean-native bignums; other bits
are reserved in these sources. The version string can fill all 33 bytes without
a NUL. The Git revision can also fill its fixed-width field. The loader checks
header version and runtime flags and, under `LEAN_CHECK_OLEAN_VERSION`, the
build revision. It does not establish payload compatibility merely by comparing
the human-readable version string. A custom Lean binary with a matching
revision is still not automatically a compatible runtime build.

The region begins with a root reference word, followed by runtime objects.
Odd reference words are immediate scalar values (value = word >> 1); even
words represent logical addresses. In the sampled little-endian 64-bit runtime,
objects have an eight-byte header; byte 6 stores constructor pointer-field
count and byte 7 stores the runtime tag. Constructor pointer fields follow
that header; scalar fields follow the pointers. Arrays have size/capacity
words before their elements; strings additionally carry a UTF-8 length and a
NUL terminator. Bignums and other special runtime tags have their own layouts.

Sources: [runtime types](https://github.com/leanprover/lean4/blob/v4.19.0/src/include/lean/lean.h),
[4.19 compactor](https://github.com/leanprover/lean4/blob/v4.19.0/src/runtime/compact.cpp),
[4.35 compactor](https://github.com/leanprover/lean4/blob/v4.35.0-rc4/src/runtime/compact.cpp),
and [experimental snapshots](https://github.com/leanprover/lean4/blob/v4.35.0-rc4/src/Lean/CompactedRegion.lean).

The crate parses legacy/v1/v2 envelopes and common object layouts; it does
not implement Lean's full deserializer. Unknown envelopes and v3 are rejected.
A future declaration reader should use explicit compiler-schema profiles and
real compiler fixtures, rather than assuming all v2 payloads have one schema.
For full semantic extraction today, use the matching Lean executable and its
environment APIs. Loading artifacts and running imported initialization code
requires trusting their producer; a correct content hash alone is insufficient.

## What the compilation pipeline does

For a normal Lake project, the flow is:

1. Elan selects the compiler from `lean-toolchain`. Lake loads the package
   configuration (`lakefile.lean` or TOML) and resolves the workspace and
   dependency packages. `lake-manifest.json` records resolved dependencies;
   it is not a complete build-input digest. A Lean lakefile is executable Lean
   configuration, so interpreting all configurations is more than parsing TOML.
2. Lake reads source headers, resolves imports using package/module search
   paths, and schedules the corresponding module facets and their dependencies.
   Its in-memory build store shares jobs by build key rather than rebuilding
   the same dependency separately for every importer.
3. Lean loads imported environments and required execution artifacts, parses and
   elaborates commands, runs macros and tactics, and produces declarations that
   the kernel checks in the ordinary trusted build configuration. Metaprograms
   can perform I/O; Lean compilation is not inherently a hermetic action.
4. The compiler writes the requested artifacts. Lake's normal module action
   requests multiple outputs in one invocation. Native compilation and linking
   are separate dependent jobs using a C compiler or the available LLVM backend.
5. Lake records input traces and artifact hashes and reuses outputs when its
   freshness checks pass. An ordinary import loads compiled environment data;
   it does not replay source elaboration and every original tactic proof.

Sources: [4.19 module jobs](https://github.com/leanprover/lean4/blob/v4.19.0/src/lake/Lake/Build/Module.lean),
[4.35 module jobs](https://github.com/leanprover/lean4/blob/v4.35.0-rc4/src/lake/Lake/Build/Module.lean),
[compiler actions](https://github.com/leanprover/lean4/blob/v4.35.0-rc4/src/lake/Lake/Build/Actions.lean),
and [build store](https://github.com/leanprover/lean4/blob/v4.35.0-rc4/src/lake/Lake/Build/Store.lean).

| Artifact | Role | Reuse constraint |
| --- | --- | --- |
| `.olean` and module-system parts | Environment declarations and persistent extension data | Compiler/runtime identity, matching dependency and part closure |
| `.ilean` | Information used by editor/tooling features | Keep with the corresponding source/build |
| `.ir.sig`, `.ir` in 4.35 modules | Separate compiler IR signatures and bodies | Matching compiler and module artifacts; loading depends on import phases |
| `.c` or optional `.bc` | Output for native compilation | Compiler options, target and imported execution dependencies matter |
| `.o`, static/shared libraries, executable | Native compiled/linked products | Target ABI, C toolchain, flags and external libraries |
| `.trace`, `.hash` | Lake freshness metadata and cached file hashes | Lake-version-specific bookkeeping, not cryptographic proof |

Use the module's artifact manifest, not a hard-coded rule that every Lean
release emits every extension. In particular, 4.19's module build code requests
`.olean`, `.ilean`, `.c` and optional `.bc`; it does not have 4.35's split
module artifact scheme.

## How Lake caches work

There are several distinct mechanisms:

- **Within one run:** jobs are shared through Lake's build store.
- **Local incremental builds:** input traces combine hashes and modification
  times. Source text hashes normalize CRLF to LF. `BuildTrace` mixes input
  hashes and takes the maximum input modification time. The build logic uses
  stored traces, artifact existence, and freshness policies; timestamps and
  cached `.hash` sidecars are performance mechanisms, not CAS verification.
- **Artifact caching in 4.35:** `CacheMap` maps an input hash to structured
  output descriptors in per-package JSON Lines files. `ArtifactDescr` identifies
  a content-hashed artifact and its extension, with local names of the form
  `{hash}.{ext}`. Module outputs include the module parts, IR, editor and C
  artifacts as appropriate. Some artifacts can be consumed from the cache;
  some, notably editor information, are restored to the build directory.
- **Remote transfer in 4.35:** cache services support downloading and uploading
  artifacts and revision output maps, including Reservoir and S3-style endpoints.
  Revision lookups can be scoped by platform and toolchain. This is existing
  content-based artifact reuse, not a general remote executor.
- **Project-specific caches:** Mathlib's `lake exe cache get` is a project tool
  invoked through Lake, not the definition of all Lake caching. Its behavior
  depends on the Mathlib checkout. This investigation did not audit its cache
  implementation, so it should not be assumed to use the same keys or protocol.

Lake's `Hash` in these sampled implementations wraps a **64-bit** value with
Lean hash/mixing operations. It is not a cryptographic CID. Preserve it for
Lake interoperability, but compute a cryptographic content digest independently
at a CAS boundary.

Sources: [traces](https://github.com/leanprover/lean4/blob/v4.35.0-rc4/src/lake/Lake/Build/Trace.lean),
[artifact descriptors](https://github.com/leanprover/lean4/blob/v4.35.0-rc4/src/lake/Lake/Config/Artifact.lean),
[cache maps and transfers](https://github.com/leanprover/lean4/blob/v4.35.0-rc4/src/lake/Lake/Config/Cache.lean),
[cache/build integration](https://github.com/leanprover/lean4/blob/v4.35.0-rc4/src/lake/Lake/Build/Common.lean),
and [job freshness logic](https://github.com/leanprover/lean4/blob/v4.35.0-rc4/src/lake/Lake/Build/Job/Monad.lean).

## A distributed Lake over the CAS

The first useful step is an artifact-cache bridge, not a full Lake replacement.
Keep Lake's configuration evaluator, import resolution and job graph. Store
original output files as raw CAS blocks and store a separate structured manifest
naming each artifact by role, module, CID and byte size. Adapt Lake's output
resolution/materialization boundary, or wrap builds initially. A stock Lean
loader still expects paths; a CAS does not make disk materialization disappear.

Distinguish **action identity** from **artifact identity**:

- An artifact CID hashes the exact bytes. Deduplication is safe even when two
  actions happen to produce identical outputs.
- An action key hashes a versioned canonical description of all declared
  inputs. A separate action-result index maps that key to an output manifest.
  A content store alone cannot answer which output a previously unseen action
  will produce, nor prove an untrusted worker performed that action correctly.

A conservative action description should cover:

- Exact Lean toolchain contents and runtime configuration, not just `4.x.y`.
- Lake/configuration evaluation result, resolved package identities, source tree
  contents and module logical names. Include generated sources and extra target
  dependencies; a Git revision alone misses dirty and untracked inputs.
- Ordered import resolution, relevant `.olean` parts, IR, plugins and native
  execution dependencies, all by content identity.
- Compiler arguments/options, environment values and search-path mapping.
- Target platform and native toolchain identity for native actions; initially
  partition even Lean artifacts conservatively until portability is measured.
- External libraries and declared filesystem/network inputs used by metaprograms
  or custom build jobs. Undeclared inputs require sandboxing or make cache reuse
  potentially unsound.

Use a canonical structured encoding such as
[DRISL](https://dasl.ing/drisl.html), the deterministic encoding for
[DASL](https://dasl.ing/) (Data-Addressed Structures & Links), when this schema
is implemented. Keep schema/version tags in the record. Do not translate a
Lake 64-bit trace directly into a trusted action CID: recover the full inputs.
The current crate intentionally does not freeze a speculative build schema.

A worker protocol can then:

1. Resolve an action key in the action-result index.
2. Fetch and verify its manifest and required blobs; materialize a stable
   module search tree, keeping split parts from the same manifest together.
3. On a miss, execute the pinned compiler with a controlled environment and
   declared inputs, capturing all requested outputs and diagnostics.
4. Upload blobs first, then the manifest, and publish the action-result mapping
   only after all required outputs exist. Record producer/provenance separately.
5. Materialize via new temporary files and rename, so a running Lean process's
   mappings are not overwritten. Avoid writable hard links to shared CAS files.

Start with module-level remote actions. They have natural import dependencies
and useful granularity. Native compilation can be separate actions with
platform-specific keys. Deduplicate in-flight work by action key; handle worker
leases, cancellation and retries independently of immutable blob storage.
Garbage collection must retain artifact and dependency closures reachable from
live manifests. Local editor rebuilds may need prioritization over batch jobs.

| Approach | Relative scope | Main difficulty |
| --- | --- | --- |
| Preserve/retrieve complete artifact bundles over Covalence CAS | Smallest increment | Consistent manifests, verified transfer, safe disk materialization |
| Integrate CAS with Lake's existing output cache | Moderate | Lake-version-specific APIs and reconciling 64-bit keys with cryptographic identities |
| Remote execution for declared Lean module actions | Substantial | Complete inputs, toolchain deployment, reproducibility and scheduling |
| Reimplement arbitrary Lake projects | Much larger | Lean DSL execution, custom facets/scripts, dynamic dependencies and external tools |

No remote scheduler, action cache, Lake replacement or fully semantic `.olean`
decoder is implemented in this crate. The byte-preserving storage and safe
inspection APIs are foundations for the first increment.

## Improving workflows now

- Pin `lean-toolchain` and dependency resolutions, and run tools through
  `lake env` when they need the project's Lean search paths and environment.
- Keep the build directory and use ordinary incremental builds; cleaning before
  every build discards reusable work. When investigating stale results, inspect
  the selected toolchain, import paths, traces and artifact family before cleaning.
- Use the cache command supported by the specific project/release. For Mathlib,
  follow that checkout's cache instructions rather than assuming Lake's built-in
  cache and Mathlib's downloader are interchangeable.
- Measure elaboration separately from native compilation/linking and artifact
  downloading. Parallelism across independent modules helps only until CPU,
  memory or storage contention dominates; a long import chain remains serial.
- Broad imports increase dependency fan-out. Changes to widely imported modules
  can invalidate many dependents, even if the source edit looks small.
- For multi-machine reuse, start with identical toolchains/platforms and complete
  artifact families. Compare repeated clean builds byte for byte before claiming
  reproducibility, and keep differing outputs for diagnosis rather than treating
  one arbitrary result as canonical.

## Validation and remaining questions

Tests generate small envelope/object buffers to exercise truncation, invalid
addresses, length overflow, size limits, disk round trips and CAS integrity.
An opt-in integration test invokes an installed `lean` to compile a tiny module,
then inspects its real root, name array and declaration-name string. Run it with:

```sh
cargo test -p covalence-lean-olean -- --ignored
```

It uses the compiler already on `PATH` and downloads nothing. The implementation
has no Lean runtime dependency. Historical envelope coverage comes from pinned
upstream implementations and generated test buffers, not a corpus of compiler
outputs from every historical release. Before promising broader compatibility,
add real outputs for each supported compiler/runtime profile and tests for
split module dependency references, extension schemas and bignum encodings.

Further experiments for distributed execution should measure byte stability
across paths, platforms, repeated invocations and parallelism settings; identify
all configuration/compilation I/O; and benchmark transfer/materialization costs
against actual module compile times. The format alone cannot settle those points.
