# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/2.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Versions cover the Rust libraries and Python bindings. These pre-alpha
development releases may contain incompatible API changes.
Rust versions such as `0.1.0-dev.7` appear as `0.1.0.dev7` on PyPI.

Dates are the first public release dates in UTC; registry publication may
follow later. Source tags and distribution artifacts for dev.2 onward are
listed in the [GitHub releases]. Dev.1 was an earlier Python-only preview.

## [Unreleased]

## [0.1.0-dev.26] - 2027-01-02

See the [GitHub release](https://github.com/hiloopai/covalence/releases/tag/python-v0.1.0-dev.26)
for Python wheels and the source distribution.

### Added

- Python callers can compute repository hash elements, apply changes to an
  `LtHash` and check a record listing against an expected digest.
- Rust and Python callers can distinguish verified, missing and corrupt
  blocks in an ordered batch. Python's `read_many` fetches each distinct
  CID once. `AsyncCas` can stream verified files or groups of blocks.
- Rust callers can use `WasmRuntime::new_pooled` to reuse allocation slots
  across calls while keeping guest memory and globals isolated.
- Rust callers can use `WasmRuntime::get_cached` to reuse a compiled module
  by CID before reading a native artifact from disk.
- Rust and Python callers can use `appview` to derive and verify secondary
  index keys, select applicable revisions and fold ordered events into
  row replacements in memory.

## [0.1.0-dev.25] - 2026-12-30

See the [GitHub release](https://github.com/hiloopai/covalence/releases/tag/python-v0.1.0-dev.25)
for Python wheels and the source distribution.

### Added

- JavaScript callers can run import-free WebAssembly from bytes or a
  precompiled module with byte transfer limits through the `/wasm` export.
- Rust and Python callers can run import-free WebAssembly modules with bounded memory,
  byte transfers, fuel, CPU time, deadlines and cancellation.
- Rust callers can inspect DRISL with `Value::visit_with_profile` without
  building an owned value. Lake uses it to read published source trees.

### Changed

- New Zstandard blocks in `covalence-cas-kv` declare their decoded size so
  small blocks need less decoder memory. Existing blocks remain readable.

### Removed

- **Breaking:** Drop `--head-workers` from `cov-lake-cache put` commands.
  S3 artifact checks use the previous default of 64 workers.
- **Breaking:** `cov-lake-cache` no longer reads `COVALENCE_LAKE_PREFETCH_OUTPUTS`.
  Unset it; Lake still fetches missing outputs on demand. For broad restores,
  use `get --seed` with a seed published by `put --seed`.

## [0.1.0-dev.24] - 2026-12-29

See the [GitHub release](https://github.com/hiloopai/covalence/releases/tag/python-v0.1.0-dev.24)
for Python wheels and the source distribution.

### Added

- `covalence-cas-search` and Python `covalence.search` index pre-split text
  in immutable segments. Search by word, phrase, prefix or filters, page by
  score or integer keys, and apply a merge without losing newer deletes.
  Set the merge policy, compression and memory use, or supply another engine
  in Rust.

- `cov-lake-cache put` also publishes an immutable [build snapshot](crates/lean/cache/README.md#build-snapshots).
  Fresh hosts can restore matching outputs with `get` without looking up
  each record separately. Existing pools and clients still work. Both
  commands support `--json` for a snapshot report.

### Changed

- `cov-lake-cache put` stores optional [artifact packs](crates/lean/cache/README.md#artifact-packs)
  alongside individual files. A cold `get` can fetch many small files in
  one request, without changing the snapshot or requiring a pool upgrade.
- `cov-lake-cache get` and `build` can fetch up to seven missing files of
  one non-archive output in parallel from S3, up from two. This reduces
  round trips on the critical path but can use more CPU and memory.
  The cache service reuses threads across requests and file reads to reduce
  the CPU cost of restoring many small files.
- `cov-lake-cache put` now checks up to 64 revision-map artifacts at once
  in S3 by default (`--head-workers`), without increasing concurrent uploads.
  `put --seed` uses faster Zstandard compression for new seed chunks, which
  may be slightly larger. Set `--seed-level` to override the new default of 6.

### Removed

- **Breaking:** Removed `covalence-sqlite-search`. Rebuild from source using
  `SegmentStore`; queries now take words rather than FTS5 syntax. For `lit`,
  call `Arena::migrate_search` on a trusted old head and publish the returned
  head before exporting. Read hit IDs from `hit.position.id`.

## [0.1.0-dev.23] - 2026-12-28

See the [GitHub release](https://github.com/hiloopai/covalence/releases/tag/python-v0.1.0-dev.23)
for Python wheels and the source distribution.

### Changed

- Rust and Python `EventIndex` accept strictly increasing positions with gaps. Consecutive histories keep their exact roots. Upgrade readers before writing gapped histories: their cursors include an event count that replay checks.

### Fixed

- Python `CachedCas` with `MemoryLruCache` no longer hashes and copies a whole block on every warm read. JavaScript `withCache` and Rust `VerifiedCas` with the new `FactCache` adapter also reuse verified blocks. Byte-only caches still check each hit.

## [0.1.0-dev.22] - 2026-12-24

See the [GitHub release](https://github.com/hiloopai/covalence/releases/tag/python-v0.1.0-dev.22)
for Python wheels and the source distribution.

### Added

- Rust, Python and JavaScript can read byte ranges of chunked files. Rust `ChunkedFile` provides `read_range` and `read_range_async`. A v2 manifest records `block_size` so readers fetch only the blocks a range touches. Writes still default to v1 for older readers.
- The Docker provider for the shared sandbox API accepts `cap_add` in Rust and Python, so an entrypoint can start as root and change user with `SETUID` and `SETGID`. Containers still have no Linux capabilities by default, and only those Docker gives by default can be added.
- Rust `covalence-cas-refs` names the current root of immutable data. `Refs` creates, moves and deletes a name only if it is in the state that the caller expects, and never uses a version twice. It has stores in memory, SQLite and S3, and one test suite that you can copy for your own.
- Python `covalence.refs` has the same stores and contract. Any object with the same methods is a store too.
- Python `covalence.cas.AsyncCas` awaits the verified reads of any store or client without blocking the event loop. It limits how many calls run at once, and `run` awaits other blocking calls under the same limit.
- Rust `Kv::parallelism` says how many blocking calls a store takes well at once, and `covalence_kv_trait::parallel` makes them.
- Rust `ChunkedFile::store_batches` and the `window` of Python `ChunkedFile.store` write several blocks at once.
- Rust `covalence-oci-build` builds each content-addressed OCI recipe once and returns an image reference that can never change. `BuildKit` builds with a local or remote daemon. One test suite checks it and any `Builder` of your own.
- Python `covalence.oci` stores recipes, pins base images and builds with the same BuildKit builder. Any object with a `build` method is a builder too.
- Rust `covalence-oci-spec` has `Repository`, `RegistryReference` and `PinnedImage`, which names an image by digest.
- Rust `covalence-cas-oci::hash_reproducible_build_context` gives two checkouts of the same files one CID.
- Python `covalence.instrument_telemetry()` records an OpenTelemetry span for each store and sandbox call, as a child of the caller's span. Spans have sizes, hits, outcomes and requested resources, but no content. Nothing is recorded until you turn them on.
- Rust `covalence-lib-telemetry` defines the same spans with `tracing`. `Traced` in `covalence-cas-client` and `covalence-app-sandbox` adds them to any store or sandbox provider.
- Rust `covalence-cas-repo` keeps each author's typed records on a CAS, with AT Protocol names. One call makes all of its writes or none, and each write can require the record's current CID. An `LtHash` digest lets readers check that they have every change.
- Python `covalence.repo` has the same repositories, digest and name checks.
- `Cas::erase` (`Cas.erase` in Python) removes the bytes of blocks from a store for good, for records that must not be kept. It refuses blocks that a scope or reader still holds. Memory, SQLite and key-value stores over memory or S3 support it.
- Rust `Kv::erase` and `VersionedS3::erase` delete every version of an S3 object and its delete markers.
- [`glu bench`](docs/benchmarking.md) runs Criterion for Rust and pytest-benchmark for Python. The report shows latency, throughput, store calls and read and write amplification (bytes moved per payload byte). Tests limit store calls and bytes to catch regressions.

### Changed

- SQLite named refs group concurrent writes into commits and use separate connections for reads. Listing names on S3 now reads refs in parallel.
- `KvCas` (`Cas.kv` in Python) over S3 makes up to 16 requests at once for `get_many`, `put_many` and `missing`, rather than one. `S3Kv::concurrency` and `Kv.s3(concurrency=...)` set how many. Writes still go one at a time in a store with an upload budget.
- S3 requests wait a random time before they are tried again, up to the earlier fixed one, so that clients that S3 slows down together do not return together.

### Fixed

- `covalence-oci-serve` reuses verified blob bytes and catalog nodes for repeated range requests instead of rereading the catalog and hashing the whole blob each time.

## [0.1.0-dev.21] - 2026-12-24

See the [GitHub release](https://github.com/hiloopai/covalence/releases/tag/python-v0.1.0-dev.21)
for Python wheels and the source distribution.

### Added

- Rust `covalence-lib-webtransport` frames bounded text streams and selects WebTransport or WebSocket before data is sent.
- Rust `covalence-lib-process` supervises process groups and provides portable commands and pipes.
- Rust `covalence-app-sandbox` launches one portable `SandboxSpec` with Docker, an HTTP gateway or your own `SandboxProvider`. A provider lists the options it can enforce and refuses any other by name. It also says whether it can suspend a sandbox, and whether files or memory survive.
- Python `covalence.sandbox` has the same providers and lets a request choose one by name or by what it can do. Any object with the same methods is a provider too.
- Rust `covalence-app-tasks` tracks task lifecycles and turns using the verified event index.
- Rust `covalence-app-relay` relays agent streams to processes, sandbox providers and authenticated tunnels.
- Rust `covalence-app-acp` connects Agent Client Protocol clients to supervised processes, WebTransport and WebSocket. Its session helpers start and restore any agent that implements `Harness`, with presets for Codex, Claude Code, Pi and OpenCode.
- JavaScript and Python check sandbox and task records and track numbered turns. Python can persist and replay a task through the shared event index.

### Fixed

- Rust `covalence-cas-history` and `covalence-app-tasks` no longer pull in
  SQLite through Prolly maps. Applications can use their own SQLite bindings.

## [0.1.0-dev.20] - 2026-12-21

See the [GitHub release](https://github.com/hiloopai/covalence/releases/tag/python-v0.1.0-dev.20)
for Python wheels and the source distribution.

### Added

- Rust and Python `WriteBatch` let graph builders read their own pending
  blocks and flush them together. Buffering is byte-limited. Publish a
  root only after all writes and the flush succeed.
- The Lean cache tool can sample active cache demand during targeted restores.

### Changed

- Verified clients forward batch writes and check all ordered receipts
  before caching any block. HTTP batches can write concurrently using
  the same pool as batch reads. Each PUT still requires a verified GET.

## [0.1.0-dev.19] - 2026-12-21

Python wheels and the source distribution are available on
[GitHub](https://github.com/hiloopai/covalence/releases/tag/python-v0.1.0-dev.19).

### Added

- Rust `covalence-cas-client` and Python `covalence.cas` can exchange
  only missing blocks within count and byte limits, check batch receipts,
  verify a complete linked graph and read a verified path from a trusted root.
- Python `Tree` builds, reads and traverses immutable v1 directories without
  a host filesystem. It uses the Rust codec and checks CAS writes and reads.
  Rust `Directory::block` and `Directory::from_block` expose the encoded
  block and recognize directories among verified blocks.
- Rust's `EventIndex` trait and `ProllyEventIndex` implementation in
  `covalence-cas-history` and Python's `covalence.events.EventIndex` track
  ordered events and the latest link per subject. Append a page, compare
  pinned roots or replay verified records.
- The Rust `cov-lake-cache` tool can use a local directory as an offline
  pool. `put --outputs-only` publishes complete outputs and reports each
  outcome in `outputs.json`. Targeted restores can report cache hits and
  bytes read.

## [0.1.0-dev.18] - 2026-12-20

Python wheels and the source distribution are available on
[GitHub](https://github.com/hiloopai/covalence/releases/tag/python-v0.1.0-dev.18).

### Added

- Python `ProllyMap` supports incremental edits, ordered range and prefix
  scans, and streaming diffs between roots. To replay a map in a fresh
  store, copy its blocks, reopen the root and call `verify()` to check
  every map node.
- Verified and cached clients now forward bounded batch reads. Python exposes
  `get_many` on both clients and an optional `window` for `walk_blocks` and
  `ChunkedFile.iter_bytes`. Rust clients enable these reads with the `batch` feature.

### Changed

- The Lean cache reads imports and includes together to avoid rereading
  most source files when selecting build targets affected by a change.

## [0.1.0-dev.17] - 2026-12-18

Python wheels and the source distribution are available on
[GitHub](https://github.com/hiloopai/covalence/releases/tag/python-v0.1.0-dev.17).

### Added

- Python `ArchiveCodec` writes single-root CARv2 archives in bounded chunks
  and verifies each block as it is read.
- Rust `Directory::decode` validates a filesystem directory block already in
  memory without a store lookup.
- Rust `BlobManifest::windows` lets callers fetch Xorb packs themselves and
  reconstruct a blob range in bounded pieces.
- Rust `covalence_lib_cid::BlockBuffer` collects a block within a byte limit,
  checks an optional exact length and verifies the CID when input ends.

## [0.1.0-dev.16] - 2026-12-18

Python wheels and the source distribution are available on
[GitHub](https://github.com/hiloopai/covalence/releases/tag/python-v0.1.0-dev.16).

### Added

- Rust `CasExt::get_facts` (feature `batch`) and Python `Cas.get_many` read verified blocks
  in order with a total byte limit. HTTP stores can share a configurable
  pool of concurrent readers across batches.

## [0.1.0-dev.15] - 2026-12-15

Python wheels and the source distribution are available on
[GitHub](https://github.com/hiloopai/covalence/releases/tag/python-v0.1.0-dev.15).

### Added

- Rust, Python and JavaScript can stream files as ordered CAS blocks and
  verify the total length and SHA-256. They share the
  `covalence.chunked-file.v1` record and a verified graph walk with
  block and byte limits.
- Rust, Python and JavaScript now offer a weighted LRU cache with optional
  expiration and usage counters. Python's `covalence.cache.cached`
  memoizes calls using a built-in or custom cache.
- Python `CachedCas` accepts a key-value cache or a writable CAS.
  `covalence.cas.decode_typed` checks supplied record bytes without a store
  lookup. JavaScript `Cas.withCache` adds a private cache for verified blocks.
- Rust `covalence-cas-checker` and Python `covalence.checker` define a
  runner contract and content-addressed records for checks on named inputs,
  including directory snapshots. Pin an OCI manifest, store an answer and
  link it to a separate receipt for each execution.

### Changed

- Python CAS clients, history indexes and Lean export storage use shared
  Rust implementations. Python can store and fetch Lean exports through
  custom `CasClient` providers.
- **Breaking:** Python `VerifiedCas` and `CachedCas` now use the native
  store key limit of 32 digest bytes. For custom clients with longer
  digests, use the client directly or address blocks by BLAKE3 or SHA-256.
- **Breaking:** Wikipedia history imports require UTF-8 XML. Re-encode
  other inputs and recompute the source pin before importing. Numeric
  history cursor fields must fit a signed or unsigned 64-bit integer.

## [0.1.0-dev.14] - 2026-12-14

Python wheels and the source distribution are available on
[GitHub](https://github.com/hiloopai/covalence/releases/tag/python-v0.1.0-dev.14).

### Added

- Rust `covalence_cas_fs::host` and Python `covalence.cas` can import and
  export verified directory snapshots on Unix. They preserve file bytes and
  empty directories, support size and count limits, and let import skip named
  paths.
- Python `Value.cid("sha256")` hashes the DRISL encoding with SHA-256.
  `DigestResult.raw_sha256` returns a raw CID when SHA-256 was computed.
- Python `covalence.cas.link`, `put_typed` and `get_typed` accept SHA-256
  and BLAKE3 links by default. Use `profile="strict"` to require SHA-256
  links. Typed writes still return BLAKE3 CIDs. Typed reads can use SHA-256
  CIDs when the store can read the corresponding raw keys.

### Changed

- **Breaking:** Python typed records now raise `covalence.SchemaError` for
  schema validation and write round-trip failures. Catch it separately from
  `IntegrityError`, which still covers invalid record CIDs, bad write receipts,
  digest mismatches and invalid DRISL blocks.

### Fixed

- Python `get_typed` can read older records after a schema adds fields with
  defaults. The schema decides how to handle unknown fields. Use Pydantic's
  `extra="forbid"` to reject them. Writes still require a canonical round trip.

## [0.1.0-dev.13] - 2026-12-12

### Added

- Python clients can compose verified reads and writes, cache blocks after
  upstream success, and store typed DRISL records with `covalence.cas`.
  `Cas.http` in Python and `HttpCas::bearer` in Rust support bounded,
  bearer-authenticated block reads and writes.

- The experimental `covalence-app-lit` Rust crate stores works, notes,
  distillations, and collections under shared entity numbers. It supports
  pinned citations, source staleness checks, exact index replay, full-text
  search snapshots, and CARv2 transfer.

- `covalence-lit` applies YAML or JSON literature manifests, imports and
  exports Moria papers catalogues, and queries and reviews arena records.
  Use a local SQLite store or exchange complete arena cuts as CARv2.

- Rust can pack Prolly branches across checkpoints using a shared CID dictionary
  and runs of unchanged children. The decoded Prolly cache stores compressed
  branches while preserving existing map CIDs and node records.

- Rust callers can use `covalence_kv_s3::VersionedS3` for async S3 requests
  on whole keys and exact version IDs: conditional and encrypted PUT, HEAD,
  streaming GET of a version or exact byte range, version listings with delete
  markers kept apart, version deletion, bucket versioning and default
  encryption, multipart create and abort, and presigned URLs signed at a
  caller-chosen instant with credentials leased for a minimum validity. Its
  errors hold no URL, query or response body, and it ignores proxy variables.
- `covalence-kv-object-store` has an `integration` feature that enables the
  upstream `object_store::integration` conformance tests.
- `S3Kv::list_with` lists a page of keys after a given key
  (`ListOptions::start_after`) and caps the page size
  (`ListOptions::max_keys`, 1 to 1,000). `S3Kv::alist_with` does the same
  without blocking, inside a Tokio runtime. Listed objects carry their
  modification time in `ObjectInfo::last_modified`. **Breaking:**
  `ObjectInfo` gains that field and is `#[non_exhaustive]`, so code outside
  the crate can no longer build it with a struct literal; read its fields
  instead. `S3Kv::list` is unchanged.

- Run fuel-bounded WebAssembly analyzers with verified content-addressed witnesses.
- Formalize ELF functions into SQLite and inspect database ranges against a chunk manifest.

- The experimental Milawa crate checks Milawa-style proofs against
  content-addressed worlds for eleven checker levels. It reads and writes the
  Milawa corpus records byte for byte, and gives alpha-equivalent declarations
  one CID. It replays each proof action offline from a CARv2 archive of the
  blocks the action read.

- The prover authority promotes a Milawa checker ref one level at a time.
  The ref moves only when the current level's checker accepts the switch
  certificate, and the move is retained with a durable receipt.

- The experimental HOL kernel checks content-addressed proof certificates.
  The proof runner executes WebAssembly components and checks their returned
  certificates in the host kernel.

- The experimental `covalence-sqlite-search` Rust crate indexes an allowlist
  of text fields in a local, contentless SQLite FTS5 index. Updates carry a
  per-document sequence number and source CID, so replays, stale and
  out-of-order changes and deletes are handled, and a checkpoint records
  progress. Snapshots are stored in a CAS and searched read-only.

- The `cas-qr` explorer encodes, renders and verifies QR references to public
  BLAKE3 blocks, object bindings and assemblies.

- The Rust workspace provides an object-file tooling facade with ELF inspection
  conventions for Rust and Python.

- Rust and Python can query read-only SQLite databases stored as CAS blobs.
  Clients can fetch whole databases or verify and cache byte ranges.

- The experimental Rust Xorb crate packs large blobs with FastCDC and supports
  verified streaming and indexed range reads from a content-addressed store.

- Experimental Lean tools read `.olean` files and Lean-NDJSON exports, store
  export graphs as DRISL blocks, and analyze declaration dependencies. The
  Python wheel includes the Lean export and graph APIs.

- Rust can read CARv1 archives and read and write indexed CARv2 archives,
  including verified import and export through a content-addressed store.

- The redb CAS cache stores BLAKE3 blocks locally with atomic batch writes,
  configurable durability and explicit removal and compaction.

- Rust callers can use `covalence_cas_memory::Table` directly to store and
  look up verified blocks by raw BLAKE3 CID without locking.
- Rust and Python can open compressed Fossil CAS stores and read existing
  Fossil repositories by SHA-1 or SHA3-256. The original SQLite store is
  also available as `SimpleSqliteCas` in Rust and `Cas.sqlite_simple` in
  Python. Both SQLite store formats support read-only opens.

- Rust and Python expose strict, BDASL and lenient DRISL decoding. Lenient is
  the compatibility default for this release. Its deprecation is planned for
  the next minor version, when default decoding will tighten. Select `bdasl`
  for BLAKE3-linked data and `strict` for SHA-256 DASL data. Rust CAS clients
  can admit validated blocks with `PutDrisl` and `AsyncPutDrisl`.
- JavaScript can encode DRISL, browse and compare Prolly maps, and inspect
  object indexes, assembly claims, Git projections, and SQLite graphs using
  verified CAS reads. Public main builds can publish a commit-pinned
  JavaScript prerelease with package checksums.
- Immutable filesystem trees on a CAS store byte names, file content and
  executable bits, symlinks, and empty directories. Checked deltas identify
  their basis and result. Python exposes immutable trees as `covalence.Vfs`.
  **Breaking:** Update the experimental Rust crate to `covalence-cas-vfs` in
  Cargo manifests and use `covalence_cas_vfs` in Rust imports.
- Writable Linux workspaces record edits in a local journal and snapshot a
  specific revision with a full root and optional origin or previous deltas.
  A retry with the same request ID returns the original receipt. Optional
  profiles preserve permissions and nanosecond timestamps.
- The `vc.cov.fs.x2.times.c15.f10` filesystem profile preserves nanosecond
  timestamps with 32 KiB file leaves and a fan-out of 1,024. It has its own
  directory marker, workspace receipt type and Linux mount control code.
- Linux FUSE mounts serve immutable trees or writable workspaces. The versioned
  ioctl and Unix socket interfaces support snapshots and fork handoffs with
  live authorization. Revocable native mounts guard data replies and
  invalidate filled pages after revocation. See the [mount documentation].
- Linux FUSE mounts with kernel caching off can use 1–64 dispatcher threads
  through the Rust session configuration or `COVALENCE_CAS_MOUNT_THREADS`.
  The defaults are eight with caching off and four for owner-only cached mounts.
- The Linux workspace fork broker can run under a dedicated non-root UID with
  `CAP_SYS_ADMIN`. A daemon-owned group socket admits the configured client,
  and the replay journal stays in daemon-private state.
- Immutable Linux source mounts can report kernel `FORGET` traffic and inode
  reclamation at shutdown with `CASFS_FORGET_STATS=1`.
- Rust workspace support for hashing and storing immutable filesystem
  directories from child CIDs, with lossless byte names and raw or DASL
  leaf links.
- `cov tree hash` and `covalence.tree.hash` hash a Unix directory without a
  destination store. The optional `sqlite-copy` feature enables verified,
  retryable copies into local SQLite.
- Checked storage clients support budgeted closure reads, optional disk cache,
  prefetch, verified offline copies and standalone export receipts. The
  `checked-ranges` CID feature verifies BLAKE3 ranges using Bao proofs.
- The object index assigns stable IDs and local numbers to mutable objects.
  It supports shared-head group commits, detached three-way merges, publishing
  named records against retained inputs, citations, assembly evidence, and
  optional retention and reclamation.
- The experimental prover checks pinned Metamath-subset proofs and replays
  their verdicts from verified inputs. Checked export receipts can admit a
  separate prover session with isolated scratch records.
- Optional `covalence-git-gix` CAS reader for loose and packed Git SHA-1 and
  SHA-256 objects, using gitoxide without invoking Git.
- Git crates parse and verify SHA-1 and SHA-256 objects and packfiles, import
  packed objects into CAS, and query or project checked trees. The OCI CAS
  checks and retains image bytes for exact export and projects ordered layers
  with filesystem metadata.
- OCI imports select one exact platform from an OCI index or Docker manifest
  list. The digest map checks exact blobs against their OCI digest and BLAKE3
  CID. Filesystem recipe changes can be applied directly or recorded as layers
  that import to the same root.
- `covalence-oci-recipe` stores pinned Dockerfile inputs, imports OCI layouts
  into SQLite and checks filesystem identity separately from runnable identity.
  It reports canonical tar digests and searches build outputs for secret canaries.
- `covalence-oci-serve` serves repository-scoped OCI images and artifacts from
  a CAS-backed Distribution registry. `covalence-oci` pulls verified OCI and
  Docker schema 2 images, pushes exact layout bytes, retains standalone
  referrers and can project or mount a retained root filesystem.
- Python can verify and retrieve pinned MediaWiki history, Common Crawl
  captures and regional OpenStreetMap cuts. The experimental wiki crate
  builds catalogues from a pinned library commit.
- Python can index successive pinned Wikipedia releases and reuse unchanged
  revisions. Release manifests link to the previous release and support
  checked reads through bounded text deltas.
- Python can import bounded OpenStreetMap full-history PBFs and query object
  versions and bounding boxes at a UTC timestamp. Queries expose tombstones,
  missing version ranges and unresolved references.
- Rust Prolly trees support typed keys and values through a node layout.
  `LexiconTree` selects the original layout used by Lake and the kernel checker,
  preserving their stored nodes and root CIDs. `Map` remains an alias.
- Rust Prolly arenas keep typed maps under stable local IDs and share decoded
  nodes between maps on one store. Compute a map's root CID without touching
  the store, or store the map with or without assigning a local ID. Edits
  update a slot after success and leave earlier snapshots readable.
- Prolly maps support streaming differences through `Map::diff_iter`,
  bounded read-through traversal, and ordered indexing in Python through
  `Cas.put_map` and `Cas.map_get`.
- The experimental Rust Prolly byte map supports atomic snapshot pins,
  historical reads, and verified promotion. Its SQLite store can compress
  changed nodes with bounded deltas and compact them without changing root CIDs.
- Rust CAS handles can open nested storage arenas with store-wide reads and
  per-arena write claims. Memory and SQLite stores support checked root pins,
  reader guards, promotion to a parent, and policy-driven collection with
  physical block and payload byte counts. SQLite records arena state across
  reopens.
- SQLite CAS supports atomic `SqliteCas::put_batch` for up to 128 blocks and
  16 MiB, alongside the unbounded `Put::put_many` trait method. Pooled readers
  can opt in to memory mapping with `SqliteCas::set_mmap_size`.
  `SqliteCas::get_many` returns verified blocks and misses in request order.
- `S3Kv::from_aws_https` enrolls an HTTPS S3 origin using a pinned CA.
  `AuthorityEndpoint` and `AuthorityCertificate` report invalid enrollment
  inputs. `S3Kv::read_versioned` returns `ReadLimit` when the object exceeds its
  byte limit. `S3Kv::replace_versioned` returns `InvalidETag` for malformed
  conditional ETags and `false` if the object is deleted during the write.
- Rust callers can use `covalence_kv_s3::FailureKind::of` on S3, KV and
  CAS errors to distinguish access failures from outages. Python exposes
  `DeniedError` and `UnavailableError` as subclasses of `StoreError`.

### Changed

- Literature arena commits batch object and number updates and update derived
  Prolly indexes from changed rows. `covalence-lit show` and filtered `find`
  use index lookups to select records.

- The experimental HOL kernel checks certificates faster: replaying the Nat
  library takes about a tenth of the time, and the HOL library tests run five
  to nine times faster. A kernel session authenticates and decodes each
  referenced constant once, and checks the limits of intermediate judgments
  without building them. It accepts and refuses the same certificates, under
  the same limits, with the same judgments. A session no longer reads a
  constant's block again after decoding it, so removing the block from the
  store mid-session does not make the constant missing; it keeps a bounded
  amount of decoded constants, including those loaded by refused
  certificates. Rust callers can reuse checked constants with `ConstantCache`
  and `Tm::decode_with_cache`, and check judgment limits with
  `Sequent::check_limits`.

- **Breaking:** Rust CAS storage lifetime APIs now use `Scope*` names, such as
  `ScopeId` and `store.scope(options)`. Migrate `ArenaScope` handles to
  `ScopedCas`. Object-index callers use `DomainId` and `DomainServer` for
  persistent numbering and `domain` for the corresponding fields. Prover job
  callers use `Authority::domain`. Existing SQLite databases and encoded
  records remain compatible.

- The bundled SQLite Rust wrapper provides owned prepared statements and typed
  results. **Breaking:** Replace direct `rusqlite` calls through the old facade
  with the wrapper’s `Connection`, `Statement`, and `query_row_with` APIs.
- **Breaking:** The complete-pack import benchmark now uses gitoxide for
  every run. Drop `--reader` from the Python harness and the reader argument
  from direct invocations of the Rust example.
- The DASL documentation now specifies the DRISL nesting limit of 126 levels
  and the `TooDeep` error at 127.
- **Breaking:** Checked staging and Python
  `Cas.put_value` require strict DRISL by default. For values with BLAKE3
  links, use `View::stage_bdasl` in Rust or pass `profile="bdasl"` in Python.
  The encoded bytes and CIDs are compatible with existing reads.
- Private scoped read-only FUSE mounts check projected permissions in the
  daemon, avoiding kernel permission refreshes during directory traversal.
- Immutable mounts reuse decoded file and directory lookups and resolved inode
  attributes within bounded caches. Each cache hit rechecks its backing facts
  through the scoped store, which can reuse verified in-memory blocks without
  hashing them again.
- **Breaking:** Prolly `Edit` and `Change` now take key and value types.
  If Rust cannot infer them, annotate with the bare type name to use byte
  keys and DASL values.
- File-backed SQLite CAS stores pool WAL readers and can combine concurrent
  writes into one commit. Pooled reads use system calls by default.
- Rust callers can construct a BDASL CID from an existing digest in a
  constant declaration with `Cid::<Bdasl>::from_digest`.
- **Breaking:** S3 GET now requires a 404 identifying `NoSuchKey` to report
  absence. Handle storage errors for ambiguous GET replies and explicit
  errors such as `NoSuchBucket`. HEAD still treats a bare 404 as a miss,
  which can mean either the key or the bucket is missing.
- **Breaking:** S3-compatible services must return an empty 412 or an S3
  `PreconditionFailed` error for a lost create-only write. Return a
  `CompleteMultipartUploadResult` for successful completion and `NoSuchUpload`
  for an already absent upload on abort. Malformed completion replies and
  ambiguous cleanup failures now surface as storage errors.

### Fixed

- `S3Kv::from_aws` and its variants use the first configured endpoint in this
  order, matching the AWS SDK for S3: `AWS_ENDPOINT_URL_S3`, `AWS_ENDPOINT_URL`,
  the profile's `services` S3 endpoint, then the profile's `endpoint_url`.

- The Git import, filesystem and query crates can be used alongside other
  SQLite bindings. Their regular dependencies no longer enable the SQLite
  backend in Prolly maps.

- Linux mounts with kernel caching off can serve several reads at once.
  Workspace reads of unchanged base files release the journal lock during storage I/O.
- The read-only HTTP mount demo reuses pooled connections after short error
  replies. It sets `TCP_NODELAY` by default.
- Layer projection accepts root-relative hardlink targets and hardlinks to
  symlinks. It ignores global PAX headers.
- Writable workspaces recover interrupted snapshots that removed a directory
  and preserve open directory handles across removal. New directories report
  their initial access time and live subdirectory link count.
- Busy mounted children retain their registration and tickets until release
  succeeds. Directory streams can resume from a previously returned position.
- Immutable mounts reclaim inactive inode identities and reuse decoded
  directory blocks while retaining per-read authorization.
- Linux mounts return `EACCES` for denied data replies from `read`,
  `sendfile` and `splice`. Linux 6.19 through 7.3.5 reports `EIO` when a
  request fails while filling the page cache.

[mount documentation]: crates/cas/mount/README.md

## [0.1.0-dev.12] - 2026-11-20

### Added

- Rust, Python and JavaScript can measure a byte stream's length and compute
  SHA-256, BLAKE3 or both in one pass with an optional byte limit. The result
  can also give the raw BLAKE3 CID without hashing the bytes again.

## [0.1.0-dev.11] - 2026-11-20

### Added

- Async streaming for Rust stores, for bodies too large to hold in memory.
  `Kv::aput_new_from` and `Kv::aget_stream` move a value as a stream of byte
  chunks, and `MemoryKv` implements both. `Cas::aput_from` and
  `Cas::aget_stream` move a block, checked: uncompressed `KvCas` stores verify
  the BLAKE3 digest and exact length as chunks pass and hold back the last
  chunk until they match. A mismatched, short or long upload stores nothing
  and fails, also when the block already exists, and a corrupt block fails in
  place of its last chunk. The trait defaults, `S3Kv` and compressed `KvCas`
  stores return `Unsupported` rather than buffering whole values.
  `Cas::aput_from` takes the block's CID before its bytes, because the key
  derives from it; callers that do not know the CID hash the bytes first or
  have the client declare it.

- `@hiloopai/covalence-js`, JavaScript bindings built with wasm-bindgen: a
  `Cas` over storage the host provides (such as an R2 bucket), with streamed
  `putFrom` and `getStream` over `ReadableStream`s, a streaming `Verifier`
  and `Hasher`, and CID helpers. It runs the Rust `KvCas`, so keys, CIDs and
  checks match the Rust library, and `putFrom` takes BLAKE3 CIDs of any codec
  as the Python `put_from` does. Errors carry a `code` (`invalid`,
  `integrity`, `unsupported`, `store` or `io`) and, where the host or a body
  threw, that value as their `cause`. `glu build` builds the package, and
  each GitHub release attaches it as `hiloopai-covalence-js-<version>.tgz`;
  it is not on npm yet.

- The store traits and `KvCas` build for `wasm32-unknown-unknown`; the
  `zstd` feature also needs a C compiler for that target, such as Clang.
  There, futures, streams and stores need not be `Send` or `Sync`, so a store
  can wrap a JavaScript object. Native targets keep the `Send` and `Sync`
  bounds.

### Changed

- `Cas::put_from` reads and checks every byte, even if the block already
  exists, so success shows the caller had the bytes, not only the CID.
  `KvCas` over a store that finds the block early, such as `S3Kv`, used to
  return without reading the rest. Python: `Cas.put_from` raises
  `IntegrityError`, `ValueError` or the source's exception for such an
  upload too.

- **Breaking:** `KvCas` reports an operation its key-value store does not
  support as `Error::Unsupported`, not `Error::Backend`. Python raises
  `UnsupportedError` rather than `StoreError`. Match `Error::Unsupported`
  to fall back to another method.

### Fixed

- `cov-lake-cache put` no longer fails when the pool holds other bytes for an
  output this host built, as when Lean writes a module's server or private
  data differently from build to build. The pool keeps its output, the put
  publishes the rest and prints how many outputs conflicted. Before, one such
  output failed every later put of the checkout.

### Security

- `cov-lake-cache` keeps its AWS credentials to itself. Lake, and the
  lakefile code it runs, no longer inherit `AWS_*` variables or the leased
  `COVALENCE_LAKE_AWS_*` credentials. Every artifact download and outputs
  lookup Lake asks for is served by the `cov-lake-cache` process that ran
  it, over a local socket.

## [0.1.0-dev.10] - 2026-11-18

### Added

- `covalence-blob-verify` checks byte streams against an expected size and
  SHA-256 or BLAKE3 digest in constant memory. Its reader withholds the last
  byte until the stream passes, so a consumer that waits for the whole stream
  never receives unverified bytes; its writer refuses bytes past the expected
  size. Both work with `std::io` and Tokio, and stop on a cancel flag or
  deadline.

- `cov-kernel-checker receipt-cache checkpoint --revision R --done FILE`
  publishes, as `R.1`, `R.2` and so on, the ledger rows of the modules checked
  so far, and `lean-check replay-built --done FILE` lists each module once its
  check succeeds. A pull of `R` takes `R`'s own index, else its newest
  checkpoint, whose ledger lacks every row not yet checked, so the run that
  pulls it replays the rest. Run a checkpoint every few minutes during a long
  replay, and pull the run's own revision before its parents, so a lost run is
  resumed rather than started again.

### Changed

- **Breaking:** `cov-kernel-checker receipt-cache push` writes an index of
  only the ledger rows that changed since the revision the checkout pulled,
  the pack of their receipts, and links to the earlier indexes it builds on
  (`mor/receipt-pack/v3`). A push that would follow 64 such indexes, or that
  changes the policy line, writes a full index of one pack again. A pull
  fetches the linked indexes and their packs at once. It still reads the full
  indexes earlier checkers wrote, and a push after an earlier checker's pull
  writes a full index. A push fails rather than name a ledger row whose receipt
  none of its packs hold. Earlier checkers cannot read the new indexes: upgrade
  every reader of a receipt scope before its first push with this checker.
- Concurrent `cov-lake-cache get --seed` runs on one host seed a repository
  once. The first takes a lock in Lake's cache folder and installs the seed;
  the others wait, print how long, then take only what the pool maps add. A
  killed run releases its lock.

### Fixed

- `SqliteCas` range reads in new database files read about the range's own
  length, rather than the block from its start to the range's end: 32 reads of
  8 MiB from a 256 MiB block read 256 MiB instead of 4.2 GiB. The store now
  creates files with SQLite's pointer map (`auto_vacuum = INCREMENTAL`).
  Opening an existing file never changes it, so files created earlier keep
  the old cost unless their operator runs `PRAGMA auto_vacuum = INCREMENTAL;`
  then `VACUUM;`. The same applies to Python `Cas.sqlite`.
- Opening a new `SqliteCas` file from several connections at once no longer
  fails with "database is locked" when SQLite refuses a lock it could never
  grant; the open tries again for up to 5 seconds.

## [0.1.0-dev.9] - 2026-11-16

### Added

- `S3Kv::address_reuse` sets how long an S3 store reuses its endpoint's
  looked-up addresses; the default is `ADDRESS_REUSE`, 5 seconds.
  `IDLE_CONNECTIONS` names `S3Kv::max_idle_connections`'s default, 16.

### Changed

- `cov-kernel-checker receipt-cache push` uploads a pack of only the modules
  whose ledger rows changed since the index the checkout pulled; the index
  (`mor/receipt-pack/v2`) names the earlier packs that hold the rest, and past
  16 packs a push merges them into one. A push no longer restores the parent's
  receipts locally first. `pull` reads these indexes and the single-pack
  `mor/receipt-pack/v1` indexes earlier checkers wrote; earlier checkers cannot
  read the new ones.
- `cov-lake-cache build`, and `get` or `dependencies` with targets, fail when a
  module belongs to more than one Lake library of its package, naming the
  module and the libraries. Such a module's trace depended on which library a
  build reached it through, so its cached build was missed in some runs.
- Every `cov-lake-cache` command that runs Lake says which Lake the toolchain
  holds: the overlay for its Lean commit, or stock Lake and why.
- `cov-lake-cache get`, `dependencies` and `build` install a missing Lean
  release toolchain into elan's directory for it while the Git dependencies
  check out and the seed downloads, from the shared pool, else from the
  release elan downloads; `put` publishes the release archive to the pool.
  Lake runs from that toolchain, which goes on `GITHUB_PATH` for later steps,
  and the toolchain gets the bundled `leantar` and Lake overlay. CI can drop
  `leanprover/lean-action` and elan: the `lake-cache` action no longer needs
  Lean, and no longer installs `leantar` itself, so update the action and the
  binary together. Keep `ELAN_HOME` on local disk, not on a lazily loaded
  sticky disk. `LAKE` still runs that Lake as found.
- A host keeps the toolchain archive it took from the pool beside Lake's
  cache, so when its Lake cache persists (a sticky disk, a developer machine, a
  prove worker) the next install only unpacks it, checked as a pool read is.
  `gc` deletes the archives of toolchains no kept scope uses.

### Fixed

- An S3 store looks its endpoint up at most once every 5 seconds, the lifetime
  of S3's DNS records, and requests that need it while a lookup is in flight
  share that lookup, each within its own timeout. Before, every request did a
  lookup, even on a reused connection, so many parallel reads could overload a
  cluster's DNS and fail with "Temporary failure in name resolution".

- `cov-lake-cache put` publishes only outputs that this checkout's own Lake
  built after the last put. It used to publish every output in the host's Lake
  cache that any checkout wrote since this checkout's first restore. It also
  re-sent outputs it had already published, and ones the pool served this
  checkout or Lake unpacked from an archive, after Lake rewrote them. A put that fails leaves them for the next
  put. When an output the pool already holds names the same content IDs, a put
  compares local bytes instead of downloading them.
- Kernel replay can update cached receipts when declarations are removed and
  added together, by ordering all receipt-map edits by key before applying them.

## [0.1.0-dev.8] - 2026-11-11

### Fixed

- Installing the Lake overlay no longer makes a concurrent Lake or Lean fail
  to start with "Text file busy": each file is closed before it is renamed
  into the toolchain. Two installs that race on one toolchain both succeed.

- `cov-lake-cache get` no longer fails with "could not acquire an exclusive
  configuration lock" on a workspace Lake has not configured: the first
  mapping install loads the workspace alone, then the rest run at once.

- A seed published by a host that itself restored from a seed holds the
  upstream snapshots again: seeds carry the upstream mapping lists
  (`revisions.json.zst` in the slot), and a seeded host keeps them.

- A Lake workspace below its repository's root keeps its own revision maps,
  module indexes and seed slots under `<owner>/<repo>/<folder>`, so
  publishing it no longer overwrites the root workspace's map of a shared
  path dependency or takes the root's seed slots.

- `cov-lake-cache` counts pods whose web identity token an EKS cluster
  issued as inside AWS, so EKS jobs with instance metadata disabled no longer
  use Transfer Acceleration, which failed against buckets without it.

- `cov-lake-cache build` records the native objects of dependencies that set
  `platformIndependent`, such as Mathlib and Aesop, which Lake's own records
  leave out, so a restore of an executable no longer compiles them.

- `cov-lake-cache put` seeds hold the files of every module whose local
  output was only its archive, as on a publisher whose build folder was
  already up to date, so a seeded host no longer unpacks those archives.

- `cov-lake-cache get --seed` seeds a checkout whose restored commit has no
  seed from the nearest seeded commit it searched, else the repository's
  newest seed, then installs the pool's maps for the rest. With no seed it
  says so instead of silently fetching every artifact.

- Restored dependency outputs reach each package's `.lake/build` again, so
  tools that run `lean` there, such as `lake env lean`, find their `.olean`
  files. Every Lake run of `cov-lake-cache`, and every later step of the
  GitHub action, sets `LAKE_RESTORE_ARTIFACTS=true`; Lake hard-links the
  files from its cache.

- Eager `cov-lake-cache get` and `dependencies` succeed against a warm
  `LAKE_CACHE_DIR`. They place every artifact themselves, once, skip any
  already in the cache, and hand Lake only the mappings; Lake's `cache get`
  failed with "permission denied" rewriting a read-only artifact that one
  mapping named twice.

- `cov-lake-cache dependencies` and targeted `get` always restore the upstream
  Mathlib/CSLib snapshot first; a pool map, which holds only what its
  publishers built, adds to it. `build` records every Git dependency and `put`
  publishes the union of every publisher's entries for a pin.

- `cov-lake-cache get -- <targets>` again fetches only the targets' closure,
  and restores no longer force Lake to copy every unpacked artifact into its
  cache; set `LAKE_ARTIFACT_CACHE=true` on hosts that keep the cache.

- `cov-lake-cache` accepts Lake manifests whose package names Lean quotes,
  such as `«riscv-zkvm»`, and uses the unquoted name for keys and `--package`.

- `cov-lake-cache` serves Lake's bulk artifact downloads from nightly-2026-11-05
  on, which no longer pass `--retry 3`, as well as from earlier releases.

- Lake cache releases include an upstream archive codec that supports embedded
  NUL strings, scalar arrays, and deeply nested data.

- Multipart uploads work on Cloudflare R2 as well as AWS S3. Part requests
  sign their SHA-256 payload hash without requiring optional S3 composite
  checksum support.

- S3 part concurrency no longer shrinks the shared idle connection pool.
  `S3Kv::max_idle_connections` configures connection reuse independently.

### Changed

- `cov-lake-cache build` records a Git dependency from the pool's map of its
  pin, without replaying the build, when that map already holds the input of
  every trace in the dependency's build folder; `put` leaves it unchanged.

- `cov-lake-cache put` leaves executables out of seeds and compresses them at
  Zstandard level 9: moria's seed shrinks from 8.12 GB to 6.24 GB.

- A seed holds every mapping of the upstream Mathlib/CSLib snapshots its
  publisher fetched, so `cov-lake-cache get --seed -- <targets>` asks
  upstream only for the snapshots it lacks.

- `cov-lake-cache get` downloads its seed while the Git dependencies check
  out, fetches different dependency mirrors at once, and logs how long each
  restore phase took.

- Restores no longer refetch an upstream Mathlib/CSLib snapshot this host
  already installed, which overwrote Lake's unpacked outputs with archives on
  every warm run, and eager restores decode the snapshot's archives in process
  too. A second worktree starts without loading the workspace to find Lake's
  cache directory.

- Eager `cov-lake-cache get` and `dependencies` decode the module archives
  they restore from the pool in process, in parallel, into Lake's artifact
  cache, so the next `lake build` runs no `leantar` for them.

- **Breaking:** `cov-lake-cache` publishes to one pool per platform and
  toolchain, shared by every repository, under `lake/` in the bucket.
  Artifacts are stored under CIDs in the key-value CAS, and each published
  package revision is a Prolly map from Lake input hash to outputs. `build`
  records every package, `put` uploads only what differs from the nearest
  published ancestor, `get` restores the nearest published first-parent
  ancestor, and `dependencies` reads the pool before upstream caches.
  `--package`, `LAKE_CI_PREFIX` and the `main-latest` pointer are removed.
  Upgrade by repinning and running `build` and `put` once on main; old
  snapshots are not read.

- **Breaking:** `cov-lake-cache build --package` selects recorded outputs while
  preserving Lake's normal build targets. Use `-- @dependency` to build a
  dependency's default targets explicitly. An unused package produces a valid
  empty snapshot; importing new code still requires its normal Lean checks.

- **Breaking:** Lake cache scopes now include the archive executable's SHA-256.
  Readers with different archive tools cannot select the same published mappings.
  Publish a fresh snapshot after upgrading; existing snapshots remain in their
  old scopes.

### Added

- The `cov-lake-cache` release archive bundles Lake overlays, and the command
  installs the one built for the project's Lean toolchain before it runs
  Lake. A no-op build of a 55,645-job workspace takes 9.3 s instead of
  11.5 s, with the same traces and outputs. `LAKE_POOL_STOCK_LAKE=1` restores
  the toolchain's own Lake.

- `cov-lake-cache put` publishes each pinned Git dependency the pool lacks as
  one Git pack, and host mirrors take pins from those packs before asking
  the Git host, so a fresh host checks dependencies out from S3.

- `cov-lake-cache gc` deletes from a host's Lake cache what only toolchain
  scopes unused for `COVALENCE_LAKE_GC_DAYS` days (14 by default) hold,
  keeping the most recent scope and any scope in use. `get` runs it when the
  cache's disk has less than `COVALENCE_LAKE_GC_FREE_PERCENT` (10) percent
  free.

- `Put::put_many` stores several values and returns their keys in order.
  `SqliteCas` writes them in one transaction, not one per value; other
  stores put them one at a time. Python: `Cas.put_many`.

- `cov-lake-cache put` publishes a module index per package revision under
  `lake/<scope>/modules/`, and a targeted `get` prefetches the outputs of the
  targets' import closure, read from the sources, in bulk before Lake runs.

- `AwsOptions::accelerate` sends `S3Kv` requests to the bucket's Transfer
  Acceleration endpoint. **Breaking:** construct `AwsOptions` with
  `..AwsOptions::default()` to pick up the new field.

- `cov-lake-cache` transfers through S3 Transfer Acceleration outside AWS, and
  through the regional endpoint inside it. Set `COVALENCE_S3_ACCELERATE` to
  `on` or `off` to override detection.

- `cov-lake-cache get` searches the commits `COVALENCE_LAKE_COMMITS` names
  instead of the checkout's own history, so a copy of a tree without its
  repository's history can restore the published build of its nearest
  ancestor.

- `covalence-lean-ltar` decodes Lake's `.ltar` module archives in memory, with
  the same output as the `leantar` that Lake cache releases bundle, including
  scalar arrays and strings with embedded NULs.

- `cov-lake-cache put` also publishes the commit's source tree under
  `lake/src/`, in the layout `hiloop prove` reads: blobs, the tree, a
  `{tree, targets}` record, then its pointer.

- `S3Kv::from_aws_with` signs with credentials another store resolved until
  shortly before they expire, then asks the AWS credential chain;
  `S3Kv::credential_lease` returns the credentials and expiry to hand over.
  `cov-lake-cache` uses them so Lake's download processes skip the credential
  chain.

- `cov-lake-cache` checks out Git dependencies from one shallow mirror per
  repository in the host's Lake cache, so a new checkout no longer clones them.

- `cov-kernel-checker` replays built Lean modules in the kernel and shares
  their receipts over S3. Releases are Linux x86-64 archives with a SHA-256,
  installed by the `kernel-checker` action.

- `cov-lake-cache get -- <targets>` restores only what those targets need.
  It fetches mappings, then builds the targets: Lake takes each artifact from
  its local cache, else downloads it, else builds the module.
- `cov-lake-cache`, a Rust command to record successful Lake builds and share
  their artifacts through the S3 transport. Publication uploads only missing
  or wrong-size objects and does not rebuild. Lake verifies restored hashes.
- Paginated `S3Kv::list` inventories with bounded responses and validation of
  object namespaces and continuation tokens.
- Release notes and automated changelog format checks in `glu check` and CI.
- Opt-in Zstandard, gzip, Brotli and HTTP `deflate` storage for Rust `KvCas`
  through `with_compression(Compression::zstd(level))`,
  `Compression::gzip(level)`, `Compression::br(level)` and
  `Compression::deflate(level)`, and Python
  `Cas.kv(kv, compression="zstd", level=3)` with `"gzip"`, `"br"` and
  `"deflate"` options as well.
  CIDs still identify the uncompressed bytes. Each representation uses
  separate keys, without automatically migrating existing blocks. HTTP
  `deflate` uses the zlib wrapper; gzip and deflate reads require a complete
  single stream with valid checksums and no trailing bytes.
- Explicit uncompressed storage through Rust `Compression::identity()`
  and `Compression::default()`, usable with `KvCas::with_compression`,
  and Python `Cas.kv(kv, compression="identity")`. Uncompressed storage
  remains the default.
- Default-enabled `zstd`, `deflate` (shared by gzip) and `brotli` Cargo
  features for `covalence-cas-kv`. Builds can omit codec dependencies;
  operations using an omitted codec return `Unsupported`.

## [0.1.0-dev.7] - 2026-10-24

### Added

- The Rust [`covalence-lib-config`](crates/lib/config/README.md) crate for
  application directories and TOML configuration. Its `config_dir`, `data_dir`,
  `cache_dir`, `state_dir` and `runtime_dir` helpers select paths with explicit
  overrides and platform defaults, without creating directories.
- Typed TOML loading in Rust: `parse<T>` parses text, `read<T>` returns
  `T::default()` for a missing file, and `read_required<T>` reports a missing
  file as an error.
- The Python `covalence.config` module, exposing the same directory helpers as
  `pathlib.Path` values and TOML `parse`, `read` and `read_required` functions
  returning dictionaries. `read` returns an empty dictionary for a missing
  file; `read_required` raises `FileNotFoundError`.
- Python type stubs and Rust/Python usage documentation for configuration
  helpers, including path override, platform fallback and error behavior.

## [0.1.0-dev.6] - 2026-10-22

### Fixed

- S3 create-only multipart writes now report an existing object correctly
  when S3 embeds `PreconditionFailed` in an HTTP 200 completion response,
  rather than raising an error. Other embedded completion errors remain
  errors.

## [0.1.0-dev.5] - 2026-10-18

### Added

- S3 upload planning through Rust `S3Kv::upload_plan` and `UploadPlan`.
- Optional shared upload payload budgets through Rust
  `S3Kv::upload_buffer_bytes` and Python
  `Kv.s3(..., upload_buffer_bytes=...)`. Insufficient capacity fails
  immediately; the default remains unlimited. The budget bounds upload
  payloads, not total process memory.

### Fixed

- Validate upload lengths, multipart geometry and allocation limits before
  reading upload sources or making upload requests. Respect the single-PUT
  size limit even with large configured parts, and return allocation
  failures as errors.

## [0.1.0-dev.4] - 2026-10-17

### Added

- Python `Cid.of_fileobj`, `Cas.put_fileobj` and `Cas.get_to` for caller-owned
  binary file objects, with required byte limits and optional exact lengths.
  Uploads verify both passes, including when reusing an existing block;
  downloads check the CID before returning successfully.
- File-object callbacks of at most 1 MiB, supporting short reads and writes
  and leaving caller-owned files open. The byte limits bound accepted
  input/output, not backend memory. Downloads can leave partial or unchecked
  bytes on failure, so callers should publish output only after success.

## [0.1.0-dev.3] - 2026-10-17

### Added

- Python `Cas.put_from(cid, chunks, length)` for ingesting iterables of byte
  chunks, checking the CID and length before publishing a new block.
- Python `Kv.s3(..., concurrency=n)` to control concurrent S3 parts and
  streaming memory use.
- Atomic create-only key-value writes through Rust `Kv::put_new`,
  `Kv::put_new_from` and `Kv::aput_new`, implemented by memory and S3 stores,
  and the corresponding `Op::PutNew` variant.

### Changed

- **Breaking:** `KvCas` writes now preserve existing blocks, including when
  writers race. Custom key-value backends must implement the new atomic create-only
  methods; their default implementations return `Unsupported`. Exhaustive
  matches on `Op` must handle the new `PutNew` variant.
- A streaming CAS write may reuse an existing block without consuming or
  validating the remaining input.

### Fixed

- Preserve Python source exceptions during streaming ingestion. If storage
  cleanup also fails, report `StoreError` with the source exception as its
  cause.

## [0.1.0-dev.2] - 2026-10-14

### Added

- The current tagged Rust/Python source line: CIDv1 identifiers, DASL values
  and their DRISL encoding, byte-range blobs and checked content-addressed
  storage traits.
- Memory, SQLite and key-value CAS implementations, with memory and S3
  key-value backends.
- Python top-level `Cid`, `Hash`, `Codec`, `Value`, `Blob`, `BlobFact`, `Fact`,
  `Cas` and `Kv` APIs, including streaming file uploads and checked downloads.
- macOS ARM64 and Linux ARM64 wheels and a source distribution, alongside
  Linux x86-64 wheels. Wheels support CPython 3.11 and later through the
  stable ABI.

### Removed

- **Breaking:** The dev.1 Python API and its `covalence.cas`, `covalence.data`,
  `covalence.lib` and `covalence.logic` modules. Applications using them need
  to migrate to the new top-level APIs.

## [0.1.0-dev.1] - 2026-09-02

This Python-only preview has no corresponding source tag in the current
public repository. These notes are based on its published wheel.

### Added

- Python hashing, CBOR, S-expression, CAS fact and logic APIs through
  `covalence.cas`, `covalence.data`, `covalence.lib` and `covalence.logic`.
- A Linux x86-64 wheel using CPython 3.11's stable ABI. No source distribution
  was published.

[GitHub releases]: https://github.com/hiloopai/covalence/releases
[Unreleased]: https://github.com/hiloopai/covalence/compare/python-v0.1.0-dev.26...HEAD
[0.1.0-dev.26]: https://github.com/hiloopai/covalence/compare/python-v0.1.0-dev.25...python-v0.1.0-dev.26
[0.1.0-dev.25]: https://github.com/hiloopai/covalence/compare/python-v0.1.0-dev.24...python-v0.1.0-dev.25
[0.1.0-dev.24]: https://github.com/hiloopai/covalence/compare/python-v0.1.0-dev.23...python-v0.1.0-dev.24
[0.1.0-dev.23]: https://github.com/hiloopai/covalence/compare/python-v0.1.0-dev.22...python-v0.1.0-dev.23
[0.1.0-dev.22]: https://github.com/hiloopai/covalence/compare/python-v0.1.0-dev.21...python-v0.1.0-dev.22
[0.1.0-dev.21]: https://github.com/hiloopai/covalence/compare/python-v0.1.0-dev.20...python-v0.1.0-dev.21
[0.1.0-dev.20]: https://github.com/hiloopai/covalence/compare/python-v0.1.0-dev.19...python-v0.1.0-dev.20
[0.1.0-dev.19]: https://github.com/hiloopai/covalence/compare/python-v0.1.0-dev.18...python-v0.1.0-dev.19
[0.1.0-dev.18]: https://github.com/hiloopai/covalence/compare/python-v0.1.0-dev.17...python-v0.1.0-dev.18
[0.1.0-dev.17]: https://github.com/hiloopai/covalence/compare/python-v0.1.0-dev.16...python-v0.1.0-dev.17
[0.1.0-dev.16]: https://github.com/hiloopai/covalence/compare/python-v0.1.0-dev.15...python-v0.1.0-dev.16
[0.1.0-dev.15]: https://github.com/hiloopai/covalence/compare/python-v0.1.0-dev.14...python-v0.1.0-dev.15
[0.1.0-dev.14]: https://github.com/hiloopai/covalence/compare/v0.1.0-dev.13...python-v0.1.0-dev.14
[0.1.0-dev.13]: https://github.com/hiloopai/covalence/compare/v0.1.0-dev.12...v0.1.0-dev.13
[0.1.0-dev.12]: https://github.com/hiloopai/covalence/compare/v0.1.0-dev.11...v0.1.0-dev.12
[0.1.0-dev.11]: https://github.com/hiloopai/covalence/compare/v0.1.0-dev.10...v0.1.0-dev.11
[0.1.0-dev.10]: https://github.com/hiloopai/covalence/compare/v0.1.0-dev.9...v0.1.0-dev.10
[0.1.0-dev.9]: https://github.com/hiloopai/covalence/compare/v0.1.0-dev.8...v0.1.0-dev.9
[0.1.0-dev.8]: https://github.com/hiloopai/covalence/compare/v0.1.0-dev.7...v0.1.0-dev.8
[0.1.0-dev.7]: https://github.com/hiloopai/covalence/compare/v0.1.0-dev.6...v0.1.0-dev.7
[0.1.0-dev.6]: https://github.com/hiloopai/covalence/compare/v0.1.0-dev.5...v0.1.0-dev.6
[0.1.0-dev.5]: https://github.com/hiloopai/covalence/compare/v0.1.0-dev.4...v0.1.0-dev.5
[0.1.0-dev.4]: https://github.com/hiloopai/covalence/compare/v0.1.0-dev.3...v0.1.0-dev.4
[0.1.0-dev.3]: https://github.com/hiloopai/covalence/compare/v0.1.0-dev.2...v0.1.0-dev.3
[0.1.0-dev.2]: https://github.com/hiloopai/covalence/releases/tag/v0.1.0-dev.2
[0.1.0-dev.1]: https://pypi.org/project/covalence/0.1.0.dev1/
