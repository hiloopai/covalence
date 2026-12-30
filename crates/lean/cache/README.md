# Lake build cache

`cov-lake-cache` shares successful [Lake](https://github.com/leanprover/lean4/tree/master/src/lake)
builds through one S3 pool that every repository, worktree and host reads.
It uses Covalence's S3 transport for credentials, pooled connections, retries
and bounded multipart transfers. Lake keeps responsibility for artifact
hashes and build dependency validation.

This command targets Lean 4.37's `2026-03-17` output mapping format. Changes
to Lake's download protocol fail explicitly and need compatibility tests.

```sh
cov-lake-cache dependencies
cov-lake-cache get --repository example/proofs
# On a fresh host that will keep its cache, start from the published seed:
cov-lake-cache get --seed --repository example/proofs -- MyLibrary
# Or fetch only what one target needs:
cov-lake-cache get --repository example/proofs -- MyLibrary.Module
cov-lake-cache build --repository example/proofs -- MyLibrary
# Share the build; where the next fresh hosts start (main), with its seed:
cov-lake-cache put --seed --repository example/proofs
```

## Pool

The pool is shared by platform and toolchain, never by repository. Its scope
is `<os>-<arch>/<toolchain>`, where `<toolchain>` is the SHA-256 of this
layout's version (`cov-lake/v1`), `lean --version` and the toolchain's
`leantar` executable. Everything lives under `lake/` in one bucket:

| Prefix | Keyed by | Holds | Written by |
|---|---|---|---|
| `<scope>/cas/sha2-256/<digest>/bytes.zst` | SHA-256 of the raw bytes | each artifact, as a Zstandard frame; every read checks the hash | any `put` |
| `<scope>/cas/blake3/<digest>/bytes.zst` | BLAKE3 of the raw bytes | revision map nodes and build snapshots | `put` |
| `<scope>/packs/v1/<cid>.zst` | BLAKE3 of an ordered list of snapshot members | optional Zstandard frame of their concatenated bytes | `put` with eligible outputs |
| `<scope>/snapshots/<repo>/latest` | workspace | the CID of a [build snapshot](#build-snapshots) | `put` with eligible outputs |
| `<scope>/out/<package>/<input>.json` | Lake input hash | Lake's output record and each artifact's CID | any `put`: what that host's Lake built since the last `put` |
| `<scope>/rev/<repo>/<commit>/<package>` | commit | the root CID of a map from Lake input to outputs and artifact CIDs | `put` after `build` recorded that clean commit |
| `<scope>/modules/<repo>/<commit>/<package>` | commit | each module's input in that build, for a targeted `get` to prefetch | the same |
| `<scope>/builds/<repo>/<lake>/<tree>` | Git tree and Lake | a build manifest: the files to place without running Lake | the same |
| `<scope>/seed/<repo>/{a,b}/` | two slots, oldest overwritten | a recorded build, unpacked, as 16 tar streams | `put --seed` |
| `src/rev/<repo>/<commit>`, `src/cas/` | commit; BLAKE3 of each blob | the commit's source tree and the targets it built | `hiloop prove publish` (the tree), `put` of a recorded build (its targets; the tree only when no record exists), root workspace only |
| `git/<owner>/<dependency>/<commit>.{pack,idx}` | pinned commit | a Git dependency's pin | `put` |
| `toolchains/<os>-<arch>/<toolchain>`, `toolchains/cas/` | Lean release | the release archive | `put`, when the pool lacks it |

`<repo>` is `<owner>/<repo>`, plus the workspace's folder below the
repository's root. A Git dependency's `rev/` and `modules/` entries use its
own repository and pinned commit.

`get` and `build` set `LAKE_OUTPUTS_ENDPOINT` unless the local pool directory
is empty when Lake starts. In that case, outputs added concurrently become
available on the next Lake invocation. The bundled overlay asks the endpoint
for `out/<package>/<input>.json` for each input its cache lacks. Stock Lake
never asks. Lake's `curl` stand-in reads a [local pool](#local-pool) directly.
For S3 it sends each output or artifact request over a local socket to the
`cov-lake-cache` process that started Lake. Lake and its lakefiles inherit
none of that process's `AWS_*` variables.

`COVALENCE_LAKE_COMMITS` names the commits `get` searches for a published
build, nearest first, instead of `HEAD` and its ancestors.
`COVALENCE_LAKE_COMMIT` names the commit `build` records and `put` publishes
under instead of `HEAD`, for a remote build of a client's tree; where the
checkout has that commit, its tree must be `HEAD`'s.

Set `COVALENCE_LAKE_DEMAND_PROGRESS=1` to sample socket activity during a
targeted `get` on stderr every 60 seconds. Idle samples are omitted.
Each `Lake cache: partial demand v1` replaces the previous sample. Counts,
decoded bytes and summed request times cover completed operations. `active`
counts open body reads and `busy_ms` counts their overlapping wall time once,
including reads still open. `elapsed_ms` starts when the socket service or
snapshot prefill starts, whichever comes first.
Only `Lake cache: demand v1` is a final summary. Snapshot installs count
as records fetched by input hash. On targeted bucket restores, their file
reads count toward demand but the snapshot itself is not an output lookup.
One pack counts as one body read, not one per file. A verified pack counts
its full decoded size, including files not installed.
Neither line covers seed downloads, upstream transfers or silent local hits.

Lake's `Fetched` steps do not count these reads. A single lookup by input
hash can install a record and all its files before Lake checks for missing
artifacts. Use `lookups` for output requests, `gets` for artifact reads
(not individual S3 ranges or retries), and `bytes` for decoded file sizes.

For an on-demand output without archives, the socket service can read up to seven
missing files at once. Across requests, the first 24 helpers use 8 MiB
ranges. When those slots are busy, up to 32 more helpers use 2 MiB ranges
from a second connection pool. This keeps the same total space for one
range per helper (256 MiB), but large files on those extra readers can take
more requests. If all slots are busy, a request reads the next file itself
instead of waiting. The service reuses up to 56 idle threads across requests
and file reads. Each reader fetches one range at a time until it is the
last in its batch. A missing file can cost up to six extra reads. Verified
files are installed in order before the record appears. Local pools and
records with archives still use serial reads within each record.

A repository can hold several Lake workspaces. One below the repository's
root, such as `projects/smt-axioms`, keeps its revision maps, module indexes
and seeds under `<owner>/<repo>/<folder>` instead of `<owner>/<repo>`, so a
path dependency on the root (`../..`) never overwrites the root workspace's
map of it and its seeds take their own two slots. Git dependency pins stay
shared. Only the root workspace publishes the commit's source tree.

Lake artifact IDs are 64-bit hashes over outputs, so artifacts from different
repositories coincide when their bytes do. Input hashes include no checkout
path. A revision map, not the pool, says which output an input has: two
builds of one input can differ, for example in logged messages.

Shared `out/` entries use atomic create-if-absent publication. Output equality
revision 1 compares actual SHA-256 constituent bytes, module mode and optional
output presence. An archive and expanded outputs can agree even when their
packing differs. Ordered olean parts and the ilean, IR signature, IR, C and
bitcode roles remain distinct; malformed or unresolved outputs fail comparison.
Generic descriptors follow the existing mapping format: null and Boolean
metadata, numeric or string artifact references, and recursive containers.
Unknown module shapes cannot fall back to generic equality.
Module artifact descriptors must be strings; numeric references remain valid
only in generic mappings. An archive's role descriptors must use the canonical
role extensions and each role path must occur exactly once in its expected
directory, so eager placement and directory-specific Lake extraction agree.
Wrong-directory entries and duplicate role paths are rejected in either order.
The archive entries must exactly match the declared role manifest; undeclared
entries are rejected because Lake extracts them even when eager placement
ignores them. The trace is handled separately and its diagnostics are excluded.
Archive normalization supports an archive-only descriptor or a module record;
nested archive or module descriptors fail explicitly.

This equality deliberately excludes diagnostic logs, timing, extraction-supplied
trace hashes, service routing and archive packaging. Logged messages may differ
between builds with the same actual outputs; the first publisher's complete
record and diagnostics stay unchanged. A different constituent or module mode
is a conflict: the pool keeps its output, and `put` publishes the rest, counts
the conflicts in its output and succeeds. Unsupported atomic creation fails
without a replacement put.
This comparison does not establish successful-compiler provenance or validate
legacy stripped archive bindings. A contradictory retained archive input hash
is rejected before that archive's outputs are installed; a matching or absent
header is not proof of which input produced the bytes.

Patched and stock `leantar` both write `LTR4` archives and report the same
version, and stock `leantar` decodes the patched opcodes `0xa0` and `0xb0` as
constructors instead of rejecting them. The executable is therefore part of
the scope.

## Commands

Before `build`, and before `get` or `dependencies` with targets, each
command fails if a module belongs to more than one Lake library of a
`lakefile.toml` package, and names each such module and its libraries. Lake
counts a module as a library's own when a glob matches it, or when a root is
a prefix of it and a glob matches that root, so a library's default root,
its name, claims every module under it. A build reaches a shared module
through either library and takes that library's `needs` and options, so the
module's trace, and the input hash the cache is keyed by, differ between
runs.

- `build` runs `lake build --wfail` once on the given targets (pass every
  target CI builds, such as executables, so they are published), records the root package's outputs,
  then replays the build once per other package, path and Git
  dependencies alike, to record its outputs too. The bundled Lake overlay
  records a module restored without its `.ltar` as its files, instead of
  packing one (`LAKE_OUTPUTS_UNPACKED`), so a recording runs no archiver;
  Lake without the overlay still packs. A Git dependency whose
  pin's map in the pool already holds the input of every trace in its build
  folder is recorded from that map instead of replayed, and `put` leaves it
  as it is. Lake's records leave out
  the native objects of a package that sets `platformIndependent`, such as
  Mathlib and Aesop, so `build` adds each one the package's build folder
  traces, and executables that link them need not compile them again. A failed build removes the previous receipt. Recording
  requires a clean checkout; put generated output under an ignored directory.
- `put` never builds. It publishes each output this host's Lake built itself
  by input hash (below), with or without a receipt. With a receipt from the
  same revision, toolchain and platform, it also publishes the
  commit's records; a stale or changed receipt publishes nothing. For each
  recorded package it builds the revision
  map locally, diffs it against the nearest published ancestor's map, uploads
  the artifacts the diff names that the pool lacks, then the map nodes the
  pool lacks, children first, and only then the revision pointer. A Git
  dependency's map is the union of every publisher's entries for its pin,
  this publisher's winning, plus the upstream snapshot Lake fetched for a
  pinned commit, for the artifacts on disk. A pin's map can still lack
  modules no publisher built.
  `--head-workers N` limits concurrent S3 HEAD requests for the map's
  artifacts (1–256, default 64). Each worker uses one thread. This does not
  change uploads or local directory checks. It cannot be combined with
  `--outputs-only`.
- `put` then records the targets `build` checked under `lake/src/`, in the
  record `{"tree": <link>, "targets": [...]}` behind the pointer
  `lake/src/rev/<owner>/<repo>/<commit>`. A commit `hiloop prove publish`
  already recorded keeps that tree, which comes from Git, not from the
  checkout, which can hold files the commit lacks. Otherwise `put` publishes
  `HEAD`'s tree: each tracked Git blob, uncompressed, in a key-value CAS under
  its raw BLAKE3 CID; the DRISL tree `{"files": {<path>: <link>}}`; then the
  record and the pointer, in that order. Blobs the nearest published
  first-parent ancestor's tree holds are not checked again.
- `put --seed` then publishes the commit's seed (below), unless one of the
  repository's two seed slots already holds it. `put --seed --seed-level 3`
  uses Zstandard level 3 instead of 6 for new seed chunks only. The full
  range supported by the linked Zstandard library is accepted: negative
  levels favor speed, 0 selects the library default, and high levels can
  use substantially more memory across the parallel streams. Readers need
  no matching option.
- `put --outputs-only` publishes by-input outputs and their snapshot. It reads
  no receipt, so it writes nothing keyed by the commit: no revision map,
  module index, build manifest, source tree, Git pack, seed or toolchain
  archive. It cannot be combined with `--seed`.
- `get` restores this repository's packages from `HEAD`, else from the
  newest of its 64 ancestors, over every parent, with a published build, and
  prints which commit it used. `COVALENCE_LAKE_COMMITS` (full revisions,
  comma- or newline-separated, nearest first) names the commits to search
  instead, for a checkout without the repository's history, such as a
  remote build's copy of a client's tree.
- `dependencies` restores the Mathlib/CSLib snapshot from upstream, then
  each Git dependency's build of its pin from the pool on top of it, so a
  partial pool map never hides upstream's artifacts.
  Without `LAKE_CI_BUCKET` it needs no credentials: it installs the upstream
  snapshots only, and the Git dependency pins build from source.
- `gc` frees the host's cache of toolchain scopes it stopped using (below).
- `scope --base <rev> -- <targets>` prints the part of `targets` that the
  change from `rev` to the working tree can affect, for CI that checks only
  what a pull request changed. A changed module reaches every module that
  imports it, through this repository's packages. A changed file that a
  module reads with `include_str` or `include_bytes` reaches that module, and
  a changed `needs` input reaches its library's modules. A library prints as
  its affected modules (`+Module`), less those another one imports. An
  executable or module prints when its import closure is affected. A change
  to a `lakefile`, `lake-manifest.json` or `lean-toolchain`, a package
  without `lakefile.toml`, or a changed file none of these rules places
  prints every target. `--exclude <glob>` (Git glob syntax, from the
  repository's root) names files Lake never reads, such as `docs/**`.
- With targets, `get` and `dependencies` install only mappings (`get` also
  those of the dependencies). `get` then runs `lake build --wfail` on the
  targets, which fetches only the artifacts they need. Before the build, `get`
  reads the targets' import closure from the sources (the `import` lines of
  each file, resolved in the packages' source folders and the root
  `lakefile.toml`'s libraries and executables), looks each module up in the
  restored revision's module index and places those entries' files as an
  eager restore does. A module whose input changed since misses, and Lake
  fetches or builds it as before. Lake takes each artifact from its local
  cache, else downloads it the first time the build needs it, else builds the
  module.

A restore diffs the published map against the root this host last installed
and hands Lake only the changed entries; Lake skips artifacts it
already has. [`pool::transfer`] is that root-to-root diff for other callers,
such as a remote builder computing a minimal upload.

Lake restores a module whose output is only its `.ltar` archive by running
`leantar` once per module. An eager restore (without targets) instead
fetches up to 64 archives at a time from a bucket or 8 from a directory
pool (`LAKE_CI_POOL_DIR`), decodes them in process with
`covalence-lean-ltar`, writes each archive's files into Lake's artifact
directory under the names its trace gives them, and installs the trace's
outputs as the mapping. It downloads every other artifact too, each once, and
never rewrites a file already in the cache: a cache entry is immutable once
written. Lake records only the mappings, then finds every file in its cache
and runs no archiver. An eager restore of the upstream Mathlib/CSLib snapshot
decodes the archives Lake downloaded the same way. Each host fetches an
upstream snapshot once per pin; `covalence/upstream/` records which it has.
Targeted restores still leave archives to Lake. With `LAKE_ARTIFACT_CACHE=true`, a cache hit
leaves a module's files in Lake's cache and links only its `.ilean` into the
package's `.lake/build`, unless Lake restores all artifacts. Tools that run
`lean` on `.lake/build`, such as `lake env lean`, need every file there, so
every Lake run of this command sets `LAKE_RESTORE_ARTIFACTS=true`, and so does
the GitHub action for later steps. Elsewhere, export it beside
`LAKE_ARTIFACT_CACHE=true`, or set `restoreAllArtifacts = true` in the root
lakefile; packages that do not set it themselves inherit it. Lake hard-links
the files, so this costs no space.

## Seeds

A fresh host otherwise has Lake fetch and unpack each module on its own: about
27,000 requests and archive decodes for one large repository. `put --seed`
also publishes the recorded build as a seed: for every input `build` checked, Lake's
local output file, without its archive, and the unpacked artifacts and native
objects it names, as 16 Zstandard tar streams. Executables stay in the pool:
a library restore needs none, and a build that does fetches each in one
request. An output Lake kept as its
archive alone is decoded first, so no host the seed fills unpacks it. The seed
also holds every mapping of each upstream Mathlib/CSLib snapshot the
publisher fetched, with the artifacts it has, and its slot's `upstream.json`
names those snapshots; a targeted restore it fills does not fetch them from
upstream. A snapshot with any mapping missing is left out. Each repository keeps two seeds
per scope under `lake/<scope>/seed/<owner>/<repo>/{a,b}/`; a publish overwrites
the older slot, its chunks first and its `manifest.json` (commit, publication
time, each chunk's SHA-256, length and file count) last. Storage stays at two
seeds per repository and scope, with nothing to delete; a toolchain change
leaves its scope's seeds behind with the rest of that scope.

With a matching revision map, `get --seed` requests a seed if the host
has no installed root package map in this scope. A targeted `get --seed`
also requests one if the installed map differs or no revision matches,
unless this workspace is already marked warm. Another repository or
subfolder can share the package name and supply a map for computing
changes without having fetched this workspace's artifacts.

The warm hint records a successful seed or root map installation for this
workspace and scope. Even a plain `get` can set it. It is neither a map
nor proof of a seed download. A host upgraded with only a different
package map may take one extra seed on its first targeted restore.

On a cold host that also runs small checks, `get --seed --defer-seed-up-to 5000
-- +Demo.A` can postpone the seed. The limit counts workspace modules across
packages, not files, bytes or toolchain imports. Only explicit `+Module`
targets qualify. There must be a matching revision map, no upstream snapshots
in the seed and an exact module index hit for each module found in the source
walk, including the targets. Otherwise the usual seed policy applies.

Deferral uses the same prefetch as an unseeded targeted restore. It installs
full mappings and lets Lake check inputs, fetch missed artifacts and build
changed sources as usual. The import walk is a prediction, not a build check.
The host leaves both seed guards cold: another narrow restore may reinstall
the root map, but a later broad one can still take the seed. Choosing a limit
trades bulk writes for individual artifact requests and can delay the start
of a seed download until after dependency checkout and the import walk.

By default the seed downloads while the Git dependencies check out and the upstream
snapshots install. The client prefers the restored commit's seed,
else the nearest seeded commit it searched, else the newest seed, since the
slots turn over with every publish and an older checkout rarely has a seeded
ancestor. Any seed is sound: Lake checks every trace, and the pool's maps add
the inputs it lacks. Without one, it says so and restores from the pool. A seed holds the whole recorded build, so pass
`--seed` where the host keeps its cache or builds most of it, such as a
developer machine or a full-library check, and not for a one-shot runner that
needs a few targets. It unpacks up to 16 streams at once beside Lake's cache.
When restoring from a directory pool into an empty artifact directory outside
Linux tmpfs, it unpacks up to eight at once to reduce contention. It adds
missing artifacts as it unpacks, taking back a stream's additions if that
stream fails its checks. It installs the output files after checking the
streams against the manifest and installing the upstream snapshots that
would rewrite them. The pool's maps install only inputs the seed does not map. Lake
still checks every trace against the sources. A seed that is missing, or fails
its check because a publish overwrote it mid-read, is reported and the restore
continues from the pool.

## Outputs by input hash

Every host shares what its Lake built, keyed by Lake's own input hash:
prove workers, pull requests, `main` and people's machines alike.

```sh
lake build Demo                 # any build, with LAKE_ARTIFACT_CACHE=true
cov-lake-cache put              # publish what this host's Lake built
cov-lake-cache get -- Demo      # elsewhere: Lake takes them instead of building
```

`put` writes `lake/<scope>/out/<package>/<input>.json`, Lake's output record
and each artifact's content ID, for every output Lake built itself, committed
or not, and the artifacts the pool lacks. Only a clean commit's recorded
build gets commit-keyed records. `get` and `build` print how many outputs
the bundled overlay fetched by input hash.

Every `put` writes what it did with each output it found to `outputs.json` in
the record directory (`--record`, else `build/lake-cache` under the root),
ordered by package, then input. A put that finds nothing writes an empty
list. Read the file after a `put` that succeeds: each `put` removes the last
report before it looks for outputs, so one that fails from there on leaves
none.

```json
{"outputs": [{"package": "demo", "input": "0123456789abcdef",
  "key": "lake/<scope>/out/demo/0123456789abcdef.json", "outcome": "created"}]}
```

- `created`: the pool took this host's output.
- `held`: the pool already held equal content.
- `conflict`: the pool holds another build's output for the input, and keeps
  it.
- `incomplete`: Lake's cache lacks an artifact the output names, so nothing
  of the output was published.

The pool holds a complete output under `key` for every outcome but
`incomplete`. That entry is the JSON object `{"record": ..., "artifacts":
{"<file name>": "<CID>"}}`: Lake's output record, and the SHA-256 content ID
of each artifact it names.

A build that fails or is stopped still leaves the outputs of the modules it
finished. `put` publishes those and no part of the others: a record Lake was
still writing is left out, and an output with a missing artifact is
`incomplete`. An artifact whose bytes are not what its name says fails the
`put`.

### Build snapshots

`put` groups a batch of by-input outputs into one immutable `BuildSnapshot`.
This works with `--outputs-only` and needs no successful build receipt. It
is a cache hint, **not** a claim that a commit, target or whole workspace
built. An incremental `put` can cover only part of a build.

The snapshot is compact UTF-8 JSON in this field order:

```json
{
  "format": "cov-lake/build-snapshot/v1",
  "scope": "<platform>/<toolchain>",
  "workspace": "<owner>/<repo>",
  "packages": {
    "demo": {
      "index": {"modules": {"Demo": "0123456789abcdef"}},
      "records": {"0123456789abcdef": {"data": "fedcba9876543210.art", "service": null}}
    }
  },
  "artifacts": {"fedcba9876543210.art": {"cid": "<raw SHA-256 CID>", "bytes": 42}}
}
```

The example adds whitespace for readability. Maps and the objects inside
records have sorted keys. The workspace includes the subfolder, if any.
Each artifact appears once, with its uncompressed length. The root is the
raw BLAKE3 content identifier ([CID](https://github.com/multiformats/cid))
of the JSON bytes before compression. The content-addressed store (CAS)
keeps the root object alongside revision map nodes.

- `put` writes the usual artifacts and `out/` entries first, then optional
  packs and the root. It writes the root CID as text in the workspace's
  `latest` pointer last. Only that pointer can move. Concurrent publishers
  can replace the hint, not each other's objects. Readers still need to trust
  pool writers.
- The snapshot uses the first publisher's record, including diagnostics.
  Conflicts, incomplete entries and incumbents with other artifact packaging
  or a cache service stay out. An empty batch leaves the pointer alone.
- A targeted `get` on a host without the current revision map uses the same
  import closure for maps and snapshots. After seeds and maps, before the
  target build, it fills missing records from the snapshot. Without targets,
  `get` tries all snapshot records for workspace packages only when no
  searched revision has a map. A build placed without Lake needs no prefill.
  Snapshot downloads use the same bounded bucket reads as [report
  prefetch](#reading-ahead-without-a-seed).
- `get` checks the canonical JSON against the verified root bytes without
  building a second encoded copy. It validates the scope, workspace and
  references across all packages, even for a narrow target. It checks the
  selected files' CIDs, sizes and Lake hashes before installing records,
  without replacing existing files. A missing artifact leaves its records
  for demand. Corrupt artifacts and local installation errors fail the run.
- Checkouts sharing a cache each validate the root. On the first missing
  record, concurrent restores of the same selection wait for one installer,
  then check which records still need work. A failed installer leaves no
  success marker. Waiters can retry together. The cache uses at most 256
  advisory lock files for this; unrelated selections can occasionally
  wait on the same lock.
- An absent, unreadable or invalid snapshot leaves normal discovery in
  place. Lake checks the actual inputs and still fetches or builds what it
  lacks. Older clients can ignore snapshots and packs.

Use `put --json` or `get --json` to append one JSON line on success. With
`--json PATH` the report goes to that file instead. The ordinary lines and
`outputs.json` keep their formats. For example:

```json
{"version":1,"action":"get","elapsed_ms":1340,"snapshot":{"status":"restored","root":"<CID>","installed":12,"downloaded":0}}
```

`published` reports the root, `records` and distinct `artifacts`. `restored`
reports the root, records installed and files downloaded by the snapshot
alone. `skipped` means no batch or no prefill needed, `miss` means no pointer
or root object, and `fallback` means the snapshot metadata could not be used.

#### Artifact packs

For cold caches, `put` can store many small files in a single extra object.
The snapshot stays byte-for-byte the same. Readers derive each pack from
its artifact table, without another index or pointer:

1. In artifact name order, skip files larger than 1 MiB. Start a new pack
   before exceeding 1 MiB uncompressed or 512 files. Omit singleton packs.
2. The key uses the raw BLAKE3 CID of the compact JSON array of
   `[name, {"cid": ..., "bytes": ...}]` pairs in that order. The value is
   one Zstandard frame of the concatenated files, with no header of its own.
   `put` re-reads and checks the local bytes for missing packs and never
   replaces an existing pack. Pack publication failures warn but do not
   prevent publishing the snapshot.
3. `get` tries a pack only for at least two missing selected files. The
   uncompressed pack may be up to twice their total size plus 1 KiB per
   individual request saved, but never more than three times their size.
   This favors one read over hundreds of small reads on a partially warm
   host. `get` checks the frame, length and every member's SHA-256 CID and
   Lake hash before placing any of them. Up to 16 packs are read at once;
   one pack at a time installs its missing selected files in the directory.

New roots and packs use Zstandard level 6 to trade some publication CPU for
smaller objects. The level does not affect the keys. Existing objects stay
in place, and readers can mix old and new frames in the same restore.

Missing, unreadable or corrupt packs fall back to the individual objects
for those files. This also works on older pools, at the cost of one miss
per attempted pack. Packs can expire independently. They trade extra storage
and publication work for fewer reads; changing the batch can change which
files share a pack. The JSON report still counts files, not requests.

### Reading ahead without a seed

For a broad restore from a bucket, you can supply a local copy of a successful
`put`'s `outputs.json`, including one from `put --outputs-only`:

```sh
COVALENCE_LAKE_PREFETCH_OUTPUTS=/cache/outputs.json \
  cov-lake-cache get --repository example/proofs -- MyLibrary
```

The report suggests input hashes, not output data. The first lookup matching
a complete row for this platform and toolchain starts one batch for that
package. Matching lookups wait for the batch. For each missing record the
service reads the pool's own entry, checks and installs its missing files as
for a normal lookup, then installs the record only if still absent. Lake
still checks the build. Unlisted inputs, archives, records of 64 KiB or more
and unsuccessful prefetches use normal lookups. Invalid reports and reports
over 32 MiB are ignored. No report is copied between hosts automatically.

Use this only when you expect to need most outputs in the package. The batch
can transfer files the targets never use. It uses up to 128 workers, each
reading one file at a time in 2 MiB ranges, without per-file helpers. This
limits simultaneous artifact range payloads in the batch to 256 MiB, not
total process memory. Normal demand can run alongside it. Prefetched records
count toward both the by-input total and the socket demand statistics, even
if Lake never asks for them. The option also applies to `build` with the
bundled overlay. Stock Lake and offline pools do not use it.

## Local pool

`LAKE_CI_POOL_DIR` names a directory to use as the pool instead of a bucket,
for a host without a network or credentials, such as a sandboxed checker.

```sh
export LAKE_CI_POOL_DIR=/cache/pool
# Restore what the directory holds, then build the targets:
cov-lake-cache get --repository example/proofs -- MyLibrary
# Share what this host's Lake built, whether or not the build passed:
LAKE_CI_POOL_DIR=/cache/built cov-lake-cache put --outputs-only --repository example/proofs
```

The directory holds each key of the [pool](#pool) as the file at that path,
such as `lake/<scope>/out/<package>/<input>.json`, so a bucket's objects
copied into a directory are a local pool. Every command reads and writes it
as it does a bucket, with the same checks:

- Each read checks an artifact's bytes against its content ID and against the
  Lake hash in its name, and an archive's retained input hash against the
  input asked for.
- Each write creates a file whole or not at all, and never replaces an output
  or an artifact, so several `put`s may fill one directory at once. A killed
  `put` can leave a file named `.tmp` and six random characters beside the
  key it was writing; nothing reads it.
- As with a bucket, the checks say what the bytes are, not which build made
  them. Use only directories whose writers you trust.

A directory that only `put --outputs-only` filled holds outputs, their
artifacts and any build snapshots, but no revision map. `get` with targets
still takes each output its build needs from it, by input hash.

A local pool is offline:

- No command opens a socket or asks a bucket. Lake's `curl` stand-in reads
  the directory itself to answer each outputs lookup and artifact download.
- `get` and `build` need permission to list and read the directory. It can be read-only.
- `get` fetches no upstream Mathlib/CSLib snapshot. The pool's maps of the
  Git dependency pins and its seed supply what they hold, and Lake builds the
  rest.
- A request of Lake's for another cache service is a miss, curl's exit status
  22, and `curl` is not run.
- `dependencies` fails, since it fetches upstream snapshots. `get` restores
  the Git dependencies' builds too.
- The directory must exist, and setting `LAKE_CI_BUCKET` as well is an error.

Install the Lean toolchain and check out the Git dependencies before running
without a network. A missing toolchain is downloaded from its release, never
taken from a local pool. A missing Git dependency comes from the pool's pack
of its pin, else from its Git host.

## Toolchain

A `lean-toolchain` naming a Lean release or nightly
(`leanprover/lean4:v4.22.0`, `leanprover/lean4:nightly-2026-11-05`) runs from
elan's directory for it, `$ELAN_HOME/toolchains/<elan's name>` (`~/.elan`
without `ELAN_HOME`), without elan. `ELAN_TOOLCHAIN` overrides the file, as
for elan. When that directory is missing, `get`, `dependencies` and `build`
install it while the Git dependencies check out and the seed downloads, and
only Lake runs wait for it: from the pool, else from the release archive elan
downloads (found through `https://release.lean-lang.org`). A toolchain
already there is used as it is. Under GitHub Actions they then add the
toolchain's `bin` to `GITHUB_PATH`, so later steps find `lake` and `lean`
without elan or `leanprover/lean-action`. `LAKE`, or any other toolchain name,
runs that Lake as found and installs nothing.

`put` publishes the release archive the first time a toolchain is used,
under `lake/toolchains/`:

- `cas/sha2-256/<digest>/bytes.zst`: the release's `.tar.zst`, byte for byte,
  which is a Zstandard frame of the tar under whose SHA-256 CID it is kept.
  Every read checks it before the toolchain is moved into place.
- `<os>-<arch>/<elan's name>`: the JSON record `{"url", "tar", "version"}`:
  the archive's URL, the tar's CID and `lean --version`, written after the
  archive.

The record's `lean --version` and the bundled `leantar` name the pool scope,
so a restore looks up its build and downloads its seed before the toolchain
arrives; once it has, its `lean --version` must match the record. The pool
holds the release's bytes only: the bundled `leantar` and the Lake overlay
are installed into the unpacked toolchain on each host.

A host keeps each pool archive it installs beside Lake's cache, at
`covalence/toolchains/<elan's name>/<tar CID>.tar.zst`, one per toolchain.
When the toolchain directory is missing but that copy is there, as on a
runner whose Lake cache sits on a sticky disk, the toolchain is only unpacked
from it, with the same check; a copy that fails it is reported, deleted and
fetched from the pool again. `gc` deletes the copies of toolchains no kept
scope uses.

Install the toolchain itself on the runner's local disk. A toolchain on lazily
loaded network storage, such as a Blacksmith sticky disk, costs seconds on its
first reads inside Lake; keep `ELAN_HOME` off it. One archive read in order
costs far less there than thousands of files.

## Host-wide local layer

Before any Lake run, `dependencies`, `build` and `get` check out each Git
dependency missing from the packages directory from a shallow bare mirror in
`covalence/git/` under Lake's cache directory. The mirror fetches only pinned
commits it lacks, at depth one, and different mirrors fetch at once;
checkouts borrow its objects through Git alternates. A mirror takes a pinned
commit from the pool first: `put` publishes each pin it lacks as one Git pack
of the commit and its tree, at `lake/git/<owner>/<repo>/<commit>.pack`, and
`git index-pack` hashes every object as the mirror takes it in. Only a pin the
pool lacks is fetched from its Git host. Lake then finds each package at its pinned revision and clones
nothing. Local-path Git URLs are left to Lake.

Lake's cache directory is the local layer. It is `LAKE_CACHE_DIR`, which this
command sets to `$XDG_CACHE_HOME/lake` or `~/.cache/lake` when unset, so CI can
save one directory: every worktree and checkout on
a host shares its artifacts and mappings. Beside them, `covalence/nodes.db`
holds map nodes, `covalence/mapped/` the root whose mappings were last
installed per scope and package, and `covalence/installed/` the root whose
artifacts were too. Restores read Lake's artifact cache without writing to it,
so a one-shot runner does not copy every unpacked artifact. On a host that keeps
its cache, export the same `LAKE_CACHE_DIR`, `LAKE_ARTIFACT_CACHE=true` and
`LAKE_RESTORE_ARTIFACTS=true` for every Lake run, this command's included: Lake then keeps each archive unpacked
in the cache after its first use, and later worktrees restore without unpacking.

Every toolchain bump starts a new scope, and Lake keeps every scope's files in
the one cache directory. Each command records the scope it uses, with the
project's `lean-toolchain`, under `covalence/scopes/`. `cov-lake-cache gc`
keeps the scopes used within `COVALENCE_LAKE_GC_DAYS` days (14 unless set),
the most recently used one, and every other scope of their toolchains. For
the rest it deletes the output records that only their installed maps, or the
upstream snapshots of their toolchains, name. It also deletes the artifacts
those name that no remaining record, kept map or kept snapshot names, along
with the scopes' own state. Records of local builds belong to no map and stay.
`gc` runs only while no other `cov-lake-cache` command holds the cache, so it
never deletes the scope in use. After every `get`, `gc` runs by itself when
the cache's file system has less than `COVALENCE_LAKE_GC_FREE_PERCENT` percent
free (10 unless set; 0 turns this off). A scope that a host used before these
records existed counts as used at its first `gc`.

Set `LAKE_CI_BUCKET`, or `LAKE_CI_POOL_DIR` for a [local pool](#local-pool).
For a bucket, credentials, region and endpoint follow the AWS
credential chain (`AWS_REGION`, `AWS_ENDPOINT_URL`, `AWS_ACCESS_KEY_ID`,
`AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, web identity, profiles or machine
roles), in the `cov-lake-cache` process only. Do not pass credentials on the
command line.

Transfers use the bucket's regional endpoint. Bucket permissions decide who
writes.

While Lake runs under this command, it stands in for `curl`. It serves pool
artifacts named by the maps it installed and passes requests for other
services, such as Mathlib's cache, to `curl` unchanged, except beside a local
pool.

Up to sixteen files upload at once, with at most two 8 MiB parts each.
Upload payload buffers are limited to 256 MiB. Native Lake can use additional
memory while validating and unpacking.

`--root` and `--record` select a project and record directory. `LAKE` selects the Lake executable. Installation should use
a pinned prebuilt binary; compiling the storage SDK in every proof CI run
would defeat the setup-time goal.

The manual `Release Lake cache` workflow builds and tests public `main`, then
publishes a Linux x86-64 archive at the `lake-cache-<commit>` GitHub release.
Pin both that commit and the archive SHA-256 in consumers. The archive targets
Ubuntu 24.04 or newer. Source installs can use
`cargo install --locked --git https://github.com/hiloopai/covalence --rev <commit> covalence-lean-cache`.
GitHub workflows can use the `.github/actions/lake-cache` composite action
pinned to a full public commit, with `revision` and `sha256` inputs. It verifies
the archive even when restored from disk and puts `cov-lake-cache` on `PATH`.
It needs no Lean: `get`, `dependencies` and `build` install the toolchain
(below). Every command that runs Lake first installs the bundled `leantar`,
which sits beside the executable, into the toolchain. The archive records the upstream
commits in `LEANTAR-REVISIONS`, their combined source tree in `LEANTAR-TREE`,
and all license notices. It combines upstream master with the pinned, unmerged
[explicit-stack fix](https://github.com/digama0/leangz/pull/22). The codec supports
embedded NUL strings, scalar arrays, and deeply nested data that older Lean
distributions cannot safely archive. It changes no Lean sources or kernel checks.

The archive also carries Lake overlays under `lake-overlay/<githash>/`: the
Lake files of a toolchain, rebuilt from a Lake that walks a no-op build faster
([lean4-lake-parallel](https://github.com/hiloopai/lean4-lake-parallel),
branches `lake-overlay/<nightly>`), at their paths under `lean --print-prefix`.
`LAKE-OVERLAYS` names each one's release and SHA-256. Every command that runs Lake
first installs the overlay whose `<githash>` is the project
toolchain's `lean --githash`; other toolchains keep their own Lake. The first
install keeps each replaced file under `lib/lean/.lake-overlay-stock/`, and
`LAKE_POOL_STOCK_LAKE=1` puts those back instead of installing. The overlay
changes how Lake walks a build, not its traces or outputs, so it is not part of
the scope: patched and stock hosts share the pool. A toolchain that already
holds the overlay's files is left unwritten, so an image can unpack the overlay
into a read-only toolchain.

Replacing the archive tool changes the scope and invalidates publication
receipts. Source installations must supply a compatible archiver themselves. Thomas owns the bundled upstream
pin; remove it once the supported Lean distribution includes
[leangz#12](https://github.com/digama0/leangz/pull/12),
[leangz#15](https://github.com/digama0/leangz/pull/15), and
[leangz#22](https://github.com/digama0/leangz/pull/22).

Run `cargo test -p covalence-lean-cache --features lake-tests` with the pinned
Lean release on `PATH` for the signed S3 server and real Lake integration
tests. They run that release through `LAKE`, except one, which installs it
from its release archive and then from the test pool. The umbrella CI calls a separate workflow for these tests so library
developers do not need to install Lean to run `glu ci`.

Maintainer: Thomas. Retire this command when Lake natively provides bounded S3
transfers and publication from a successful recorded build without rebuilding.

## Changing and releasing the cache

Keep flags, environment reads and terminal output at the command boundary.
Pass the resolved pool into operations. Share private helpers for workers,
transfer limits, file placement and record parsing before adding another
implementation. Move a helper into a library when a second crate needs it.

- For a new optimization, show at least **10% less end-to-end CLI time or
  peak memory** on a representative workload, or fewer store requests.
  Allocation counts alone do not qualify. For consolidation, do not increase
  requests or object bytes. For either change, no other workload may regress
  by more than **3%** in time or peak memory beyond measurement noise.
  Use the [baseline and measurement instructions](guardrails/README.md).
- Require one human review for changes to the Lake cache, the key-value
  content store or the S3 client. Passing automation does not count.
- Plan at most **one cache release and one `hiloop` pin bump per day**.
  Urgent correctness fixes are exempt from the cadence, not the checks.
  Include the change range, changelog entries, benchmark report and previous
  pin SHA for rollback. Check the candidate on staging before production
  and record the result with the pin change.
