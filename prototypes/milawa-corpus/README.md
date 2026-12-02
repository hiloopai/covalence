# Milawa Corpus

Build and verify content-addressed Milawa event corpora and source archives.

A content-addressed store (CAS) keeps blocks under names computed from their
bytes. A [content identifier (CID)](https://dasl.ing/cid.html) names the hash
and codec of a block. [DASL](https://dasl.ing/) defines the blocks' data model
and [DRISL](https://dasl.ing/drisl.html) defines its deterministic encoding.
This prototype uses BLAKE3 for raw and DRISL blocks.

## Run

From the Covalence checkout with the pinned Rust toolchain:

```sh
manifest=prototypes/milawa-corpus/Cargo.toml
fixture=prototypes/milawa-corpus/fixtures/eleven.sexp
store=$(mktemp -d)
root=$(cargo run --locked --manifest-path "$manifest" -- ingest "$fixture" --store "$store")
cargo run --locked --manifest-path "$manifest" -- verify "$root" --store "$store"
cargo run --locked --manifest-path "$manifest" -- diff-levels "$root" 1 2 --store "$store"
cargo run --release --manifest-path "$manifest" -- bench
```

The store is a directory with one file per raw BLAKE3 CID of the block bytes.
Every read at the verification boundary checks the digest and then checks the
record's declared codec. Slice blobs use raw CIDs for packaging. Keep the
corpus root and its reachable blocks together when copying a store.

The benchmark compares packed arenas with an expanded DRISL tree of cons
pairs. The tree represents symbols and out-of-range integers with single-field
maps, and represents nil, strings and i64 integers with DRISL scalars.

```
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;
use covalence_proto_milawa_corpus::{ingest, verify_corpus};

let cas = MemoryCas::default().into_dyn();
let corpus = ingest(cas.clone(), "(VERIFY IDENTITY T (WITNESS T))")?;
assert_eq!(verify_corpus(cas, corpus.root)?, corpus);
# Ok::<(), covalence_proto_milawa_corpus::Error>(())
```

## Reader and levels

The reader accepts one proper list of event forms or a sequence of top-level
event forms. Each top-level expression has its own label scope. In an exported
list, a label can be shared by different events. Labels must have completed
definitions before use. The reader handles line and nested block comments,
quote shorthand, dotted pairs, strings, symbol escapes, and signed decimal
integers of arbitrary precision. It folds unescaped symbol characters to
uppercase. The symbol named `NIL` denotes the empty list and `T` is a symbol.
The supported subset treats package qualifiers as symbol text and rejects
unsupported dispatch macros.

An event retains the entire original normalized syntax. `Event::fields`
exposes the common positions for definitions, theorems, Skolem witnesses and
switches. Unknown tags retain their arguments and any dotted tail. A theorem
index row identifies a `VERIFY` or `THEOREM` event and its supplied syntax.
Checker acceptance is established by replay.

Level 1 contains the kernel events before the first promotion. A promotion
begins its destination slice. Ten promotions yield eleven levels. Native
`(SWITCH checker)` has an implied next level.
`(SWITCH level checker certificate ...)` explicitly names its next level.
To select which symbolic switches begin epochs in a derivative export, pass
`--boundaries FILE` with increasing zero-based SWITCH event ordinals,
separated by whitespace. Numeric switches always mark boundaries.

## Stage files and levels

Upstream Milawa saves its event history as 13 stage files in `Proofs/`.
[`export.lisp`](https://github.com/acl2/acl2/blob/3c2063473dc78fcb411df37459412a678740118d/books/projects/milawa/ACL2/bootstrap/jitawa/export.lisp)
reads them in this order, which `canonical_event_slice_order` returns:

| Stage files | Count | Level |
| --- | --- | --- |
| `utilities.events`, `logic.events` | 2 | 1, the kernel |
| `level2.events` … `level11.events` | 10 | Each ends by switching to its level |
| `user.events` | 1 | 11, after the last switch |

There are ten `levelN` files because the kernel has no promotion. Each
`levelN` book proves the level N checker sound, then ends with its
`(SWITCH LEVELN.PROOFP)` and a `FINISH` marker. So most events in
`levelN.events` belong to level N−1 in the corpus. Level N holds that
SWITCH and the following stage's events up to its own SWITCH. `user.events`
has no SWITCH and lies entirely in level 11.

`ingest-dir DIR` reads the 13 files from `DIR` in that order and ingests them
as one stream. Its root equals `ingest` over the files joined with newlines
in the same order. It also checks the layout. Each `levelN` file must contain exactly the
promotion into level N, and the other stages must not contain a promotion.
Other files in `DIR`, such as `primitives.events` and proof directories, are
ignored. The files must hold the events as the corpus should pin them. Raw
upstream stage files name a proof file in each `VERIFY` and `DEFINE`. The
export replaces each name with that file's first form and drops `FINISH`
records; `ingest-dir` keeps events as written.

```sh
manifest=prototypes/milawa-corpus/Cargo.toml
stages=/absolute/external/milawa-stages  # utilities.events … user.events
store=/absolute/external/milawa-cas
root=$(cargo run --release --locked --manifest-path "$manifest" -- ingest-dir "$stages" --store "$store")
```

Within a slice, canonical keys order events by CID and preserve repeated
occurrences. Distinct declarations of the same name in one level are rejected
as ambiguous. A declaration in a later level replaces the preceding binding.
The canonical corpus represents membership and the closed world at each level.
Replay that depends on within-level source order requires a separately
pinned schedule.

## Record schemas

All structured records are DRISL maps. The record name is the `$type`
field. All structured links are DRISL BLAKE3 CIDs except `slice.raw`. Counts
and levels are unsigned 32-bit integers in DRISL integer fields.

| Record | Fields |
| --- | --- |
| `vc.cov.milawa.arena.v1` | `symbols` list of strings, `atoms` list of `[tag, string]` pairs, `nodes` packed byte string, `imports` list of arena links, `root` u32 |
| `vc.cov.milawa.event.v1` | `arena` link, `tag` symbol spelling, `name` declaration name or null |
| `vc.cov.milawa.world.v1` | `declarations` and `events` through this level, `slices` through the previous level |
| `vc.cov.milawa.slice.v1` | `level`, `raw` raw BLAKE3 link, `event_count`, `checkpoint` link to the world snapshot, `promotion` event link or null |
| `vc.cov.milawa.checkpoint.v1` | `level`, `slice` link, `declarations`, `events`, `slices` through this level, `promotion` event link or null |
| `vc.cov.milawa.corpus.v1` | Final `declarations`, `events`, `slices` roots, `event_set`, `theorem_set`, `switch_set`, `levels` list of closed checkpoints, `event_count`, `naming` equal to `1=kernel;2..11=level2..level11` |

An arena visits cons heads before tails and assigns a node ID on the first
post-order occurrence of each structurally distinct node. Symbols sort
by UTF-8 bytes. Atoms sort by tag and UTF-8 bytes, with tag 0 for normalized
decimal integers and tag 1 for strings. Imports sort by binary CID and
represent foreign arena roots. A node starts with one byte and uses
little-endian u32 operands. The tags are 0 for nil, 1 for symbol, 2 for
integer, 3 for string, 4 for cons with head and tail node IDs, and 5 for
import. All tables contain only entries reachable from the root. This flat
layout keeps DRISL nesting constant as term depth grows. Labels and the
choice of inline versus shared syntax produce the same arena bytes. Text
ingestion lowers each event independently, including source terms that were
shared across events. The arena codec and verifier also support explicit
foreign arena links.

The slice blob encodes a DRISL list of `[event_key_bytes, event_cid]` pairs
in ascending key order. An event key is the concatenation of the big-endian
u32 level, the event's binary CID, and the big-endian u32 zero-based
occurrence among equal CIDs in that level. Prolly maps use these event keys,
UTF-8 declaration names, and big-endian u32 slice levels respectively.
`Map::diff_iter` compares any two declaration roots. The typed sets use the
same event key bytes under `milawa.event.v1`, `milawa.theorem.v1` and
`milawa.switch.v1`. The embedded CID in each key identifies its event.
The world snapshot in the slice uses the preceding slice map so the closed
checkpoint can pin the current slice without a CID cycle.

Verification checks the hash and schema of every reachable block, opens the
Prolly maps and typed sets, and rebuilds canonical roots in a separate memory
store to check cross-record consistency. It returns typed missing and
corruption failures. The store can contain additional unreferenced blocks.

## Source and proof archives

Use `pack` for a byte-preserving archive of all regular files under the input
directory, including hidden files and empty files. Paths must be UTF-8, and
the input must have files for all eleven levels. Pass the pinned ACL2
`books/projects/milawa` directory, its `ACL2/` subdirectory, or an export
directory with stage directories or stage files. The SHA is recorded as
supplied. `verify-pack` checks it against the expected SHA supplied
independently by the caller.

`level_for_source_path` groups files by stage, ignoring a leading `ACL2/`:

- `bootstrap/<stage>/`, `Proofs/<stage>/` and `Proofs/<stage>.events` take
  the stage's level from the table above. So `user` goes into level 11.
- Named level books under `levels/`, including their `.sys` reports, take
  their level.
- A top-level `<stage>/` or `<stage>.events` takes the stage's level. An
  export directory can also name the kernel `level1`.
- Shared sources and everything else go into level 1.

This grouping describes the source archive. The event DAG from `ingest` has
its own SWITCH-based level boundaries and root.

```sh
manifest=prototypes/milawa-corpus/Cargo.toml
cargo build --release --locked --manifest-path "$manifest"
cli=prototypes/milawa-corpus/target/release/milawa-corpus
source=/tmp/acl2-milawa/books/projects/milawa
sha=$(git -C /tmp/acl2-milawa rev-parse HEAD)
output=/tmp/milawa-pack  # Must be a new path outside the source tree.
"$cli" pack "$source" "$output" --upstream-sha "$sha" --bundle
"$cli" verify-pack "$source" "$output" --upstream-sha "$sha"
"$cli" verify-pack "$source" "$output" --upstream-sha "$sha" --bundle
"$cli" publish-dry-run "$source" "$output" --upstream-sha "$sha" > r2.tsv
"$cli" publish-verify "$output" r2.tsv > publish-local.json
```

The root is the BLAKE3 CID of a DRISL list
`["vc.cov.milawa.files.v1", upstream_sha, level_links]`. Each linked level
is `["vc.cov.milawa.files.level.v1", number, files]`, where files are
`[relative_path, blob_manifest_link]` pairs sorted by path. Each file uses
the [Xorb blob manifest](../../crates/cas/xorb/README.md) and FastCDC.
Chunk encoding selects the smallest of literal, LZ4 and BG4-LZ4, and a
pack is at most 64 MiB. Identical pack bytes share one raw BLAKE3 CID.

`manifest.car` is a fully indexed CARv2 with the root, level records and
blob manifests. Its pack links resolve against `packs/`. With `--bundle`,
`pack` also writes a fully indexed `bundle.car` with the same root and all
pack blocks embedded. The verifier compares the full source inventory and
streams every file back through Xorb's digest checks and a byte comparison.
See [MANIFEST.md](MANIFEST.md) for measurements at the pinned ACL2 revision.

The dry run verifies the split archive and emits a tab-separated list of
the CAR manifest and linked packs with their local path, R2 key, public URL,
size and raw CID. It uses the
C3 production read layout, with keys
`blake3/<lowercase-base32-digest>/bytes`, and rejects objects over the
Worker's 32 MiB verification limit. The TSV uses paths relative to the current
directory when the output argument is relative. An authorized publisher
can upload the files from the same directory using its R2 endpoint and
credentials after reviewing them for public distribution.

`publish-verify OUTPUT r2.tsv` checks a TSV before and after upload, without
the source tree. It prints a JSON report with objects sorted by R2 key and
fails if any of these is false:

- The header and every row match the `publish-dry-run` format.
- Each `r2_key` is `blake3/<lowercase-base32-digest>/bytes` for its
  `raw_cid`, and each `url` is the public endpoint or the legacy
  `https://cas.autoresearch.inc` endpoint followed by the key.
- Each object is at most 32 MiB, has its listed size and hashes to its
  `raw_cid` in `OUTPUT`.
- The rows list `manifest.car` once and exactly the packs that its blob
  manifests link, with no duplicate keys.

With `--online`, it also fetches every key from `--endpoint` (default
`https://public-cas.autoresearch.inc`) using `curl`. It reports each object as
`published` (200 with matching size and BLAKE3 digest), `missing` (404),
`mismatch`, `unreachable` or `http-<status>`. Any outcome other than
`published` or `missing` fails the check. Add `--require-published` to also
fail on `missing`.

The complete workflow is:

```bash
set -o pipefail
"$cli" publish-verify "$output" r2.tsv > publish-local.json
"$cli" publish-verify "$output" r2.tsv --online > publish-before.json  # Reports missing keys.
tail -n +2 r2.tsv | while IFS=$'\t' read -r path key _; do
    aws --endpoint-url "$R2_ENDPOINT" s3 cp "$path" "s3://hiloop-cas-public-v1/$key" || exit
done
"$cli" publish-verify "$output" r2.tsv --online --require-published > publish-after.json
```

## External Milawa exports

The code and checked-in fixture use `CC0-1.0 OR MIT OR Apache-2.0`. Keep the
upstream ACL2/Milawa tree, generated event files, and any CAS produced from
them outside this checkout and under the applicable upstream terms. Use only
synthetic inputs in this repository and its CI. The `gpl_boundary` test
rejects upstream source, proof, CAR and Xorb file extensions, files named
like CAS blocks, upstream license and copyright headers, and fixtures
without a `; Synthetic` header or over 16 KiB.

1. In a separate ACL2 checkout, build the Milawa books and proof data using
   the [upstream instructions](https://github.com/acl2/acl2/tree/master/books/projects/milawa).
   Pin the ACL2 revision. From
   `books/projects/milawa/ACL2/bootstrap/jitawa/`, run
   [the export book](https://github.com/acl2/acl2/blob/master/books/projects/milawa/ACL2/bootstrap/jitawa/export.lisp)
   in the upstream ACL2(h)/CCL environment with the proof files in their
   expected relative locations. The generated compatible Lisp text is
   `full.events`. Pass that file to the CLI, or pass a directory of the 13
   converted stage files to `ingest-dir`.
2. In this checkout, use absolute external paths for the input and store.

   ```sh
   manifest=prototypes/milawa-corpus/Cargo.toml
   export_file=/absolute/external/acl2/books/projects/milawa/ACL2/bootstrap/jitawa/full.events
   external_store=/absolute/external/milawa-cas
   root=$(cargo run --release --locked --manifest-path "$manifest" -- ingest "$export_file" --store "$external_store")
   cargo run --release --locked --manifest-path "$manifest" -- verify "$root" --store "$external_store"
   ```

3. The native export drops `FINISH` records and expresses promotions with
   symbolic `SWITCH` forms. Confirm the reported level count for the pinned
   artifact. Keep source-order replay data and the CAS private unless the
   upstream terms and your distribution policy allow publishing them.

The CLI holds the UTF-8 input and current top-level syntax graph in memory.
A single exported list can therefore require substantially more memory than
its file size. CI and the benchmark use the synthetic fixture. See
[HANDOFF-E4.md](HANDOFF-E4.md) for the checker boundary.
