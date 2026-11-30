# covalence-cas-vfs

Immutable filesystem trees, chunked files, and deltas between trees, on a
content-addressed store.

- A **tree** is a directory and everything under it, named by one CID. Equal
  trees have equal CIDs, however they were built, and an edit shares every
  unchanged directory and file with the tree it started from.
- A **file** is one block, or an index over fixed-size chunks, so a byte
  range can be read and checked without the rest of the file.
- A **delta** names a basis tree, a result tree and the changes between
  them. A store that has the basis needs only the delta to build the result.

Status: experimental. The format carries the generation tag `x1`; its
parameters are candidates, and no `x1` CID is a stable identifier.

[`SPEC.md`](SPEC.md) specifies the format byte for byte. This page is the
design note: what is recorded, how it is encoded, and why.

## Terms

- A [CID](https://dasl.ing/cid.html) names bytes by their hash and a codec
  that says how to read them. A *block* is bytes stored under their CID in a
  content-addressed store (CAS), here any `covalence-cas-trait` store.
- [DRISL](https://dasl.ing/drisl.html) is the deterministic CBOR encoding of
  [DASL](https://dasl.ing/): equal values encode to equal bytes. A *record*
  is a DRISL map; a *raw* block is plain bytes.
- A Prolly map (`covalence-cas-prolly`) is a search tree whose node
  boundaries are chosen by hashing keys, so the same entries give the same
  root whatever edits produced them.
- A *profile* fixes every choice that affects a CID, and has an ID.

## Unix host operations

Unix builds include directory import, capture, hashing and restore. Enable
the `sqlite-copy` Cargo feature to use `host::copy_to` and its durable SQLite
receipt.

## Example

```rust
use covalence_cas_vfs::{Edit, Error, Path, Profile, Tree, apply, diff};
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;

fn main() -> Result<(), Error> {
    let cas = MemoryCas::default().into_dyn();
    let lemma = Path::parse("src/lemma.lean")?;
    let origin = Tree::empty(cas.clone(), Profile::CANDIDATE)?
        .write(&lemma, b"theorem a : True := trivial\n", false)?
        .make_directory(&Path::parse("build/cache")?)?;

    // Edit, and take the delta from the origin.
    let edited = origin.write(&lemma, b"theorem b : True := trivial\n", false)?;
    let (_cid, delta) = diff(&origin, &edited)?;
    let edits: Vec<_> = delta.edits(cas.clone())?.collect::<Result<_, _>>()?;
    let entry = edited.lookup(&lemma)?.expect("the file is there");
    assert_eq!(edits, [(lemma.clone(), Edit::Set(entry))]);

    // Replaying the delta on the origin gives the edited tree.
    assert_eq!(apply(&origin, &delta)?.root(), edited.root());

    // Reverting gives the origin's CID again, and an empty delta from it.
    let reverted = edited.write(&lemma, b"theorem a : True := trivial\n", false)?;
    assert_eq!(reverted.root(), origin.root());
    assert!(diff(&origin, &reverted)?.1.is_empty());
    Ok(())
}
```

## Design

### What a tree records: the source profile

The `source` profile records what a source tree needs and nothing that
varies between machines:

| Recorded | Not recorded |
| --- | --- |
| names, as bytes: 1 to 255 bytes, no `0x00` or `/`, not `.` or `..`; need not be UTF-8, never normalized | owner, group, permission bits other than the executable bit |
| for a file, its content and whether it is executable | timestamps, inode numbers |
| for a symbolic link, its target bytes, kept exactly | extended attributes and access control lists |
| directories, including empty ones | hard-link identity, sparse extents, devices, FIFOs, sockets |

- Empty directories are kept: removing the last entry of a directory leaves
  it in place. A tree that drops them cannot round-trip a workspace.
- Names that a mount cannot represent are rejected when a tree is written
  and when it is read, rather than mangled.
- Anything in the right-hand column needs another metadata profile, with its
  own ID. This one will not grow optional fields.

### Directories and entries

A directory is a Prolly map from names to entries, and is named by the map's
root. An entry is a short DRISL list:

| Entry | Encoding |
| --- | --- |
| file | `[0, link, size]` |
| executable file | `[1, link, size]` |
| symbolic link | `[2, target]` |
| directory | `[3, link]` |

- **The map is the existing one,** with its node records, key order and
  boundary rule unchanged. `SPEC.md` restates the rule so that the format
  can be implemented from one document.
- **A small directory is one block** (a single leaf), and a large one is cut
  into nodes of about 64 entries, so listing, lookup and diff of a directory
  with a million entries read only the nodes they need.
- **The size is in the entry,** so `stat` needs no further block, and the
  file's layout can be checked against it.
- **A link target is in the entry,** not in a block of its own. Reading a
  link then costs no extra fetch, and targets are short.
- **Entries are lists, not maps:** about half the bytes in a large directory.

### Files

A file of at most one chunk is a single raw block, and its *content link* is
that block's raw BLAKE3 CID. A larger file is cut into fixed-size chunks,
each a raw block, under index nodes that record each child's length:

```text
{"$type": "vc.cov.fs.x1.file", "children": [[length, link], ...]}
```

Every node is full except the last of its level, so content has exactly one
link per profile, the child at an offset is found by arithmetic, and a range
read fetches one index node per level and the chunks the range covers. A
reader checks each node and chunk against what its parent records before it
returns a byte.

The layout is fixed by two numbers, written into the profile ID as
`c<chunk bits>.f<fan-out bits>`:

- the chunk size, which is also the cutoff below which a file is one block;
- the fan-out: the most children an index node has.

The empty file is the empty raw block. The last chunk holds whatever is left,
from one byte up to a full chunk.

**Two names, two types.** A file's bytes have a *flat CID*, the raw BLAKE3
CID of the whole stream, which names the bytes whatever profile they are
stored under. A *manifest* is the CID of the root of a file's index: it names
one profile's encoding of the bytes, and another profile generally gives the
same bytes another manifest. The content link of a file of at most one chunk is its flat
CID; a larger file's is its manifest. `FileLink` keeps the two apart as
`Flat(Blake3)` and `Manifest(ManifestCid)`. Nothing in a manifest states the
flat CID, and a statement would not be evidence: `file::flat` and
`file::verify_flat` tie the two together by reading the bytes under the
manifest and hashing them. `file::rechunk` moves a file to another profile,
and `file::import_flat` brings in a flat blob of any length.

**Edits follow the change.** `file::edit` resizes a file and writes patches
over it, reading and storing only the chunks that change and the index nodes
above them. Appending to a file or truncating it costs its last chunk and one
node for each level of the index; the result is the content the edited bytes
would get if stored from scratch.

**Proposed parameters: `c20.f10`**, 1 MiB chunks and a fan-out of 1024.

- One index node of at most 48 KiB covers 1 GiB, and two levels cover 1 TiB.
- The chunk size is a power of two that matches common practice for
  fixed-size chunking, and a chunk is a plain BLAKE3-named block, so an
  authenticated subrange of a chunk can later be served by a BLAKE3 range
  proof without changing this format.
- Fewer, larger blocks keep the number of objects a store must index low.

The cost is the cold small read. Counted in memory on a 256 MiB file, with
nothing cached between calls (`cargo run --release -p covalence-cas-vfs
--example layout_costs`):

| Profile | Chunk | Fan-out | Blocks stored | Index bytes | Sequential read, 32 × 8 MiB | Random 4 KiB read | 16-byte overwrite |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `c20.f10` | 1 MiB | 1024 | 257 | 12,069 | 256.37 MiB | 2.0 blocks, 1037.8 KiB (259×) | 2 blocks, 1035.8 KiB |
| `c18.f10` | 256 KiB | 1024 | 1,025 | 48,165 | 257.47 MiB | 2.0 blocks, 308.4 KiB (77×) | 2 blocks, 303.0 KiB |
| `c16.f10` | 64 KiB | 1024 | 4,101 | 192,883 | 257.48 MiB | 3.1 blocks, 116.9 KiB (29×) | 3 blocks, 111.3 KiB |
| `c16.f7` | 64 KiB | 128 | 4,129 | 195,204 | 256.23 MiB | 3.1 blocks, 77.0 KiB (19×) | 3 blocks, 71.4 KiB |
| `c12.f10` | 4 KiB | 1024 | 65,601 | 2,954,532 | 258.91 MiB | 4.0 blocks, 56.0 KiB (14×) | 3 blocks, 52.0 KiB |
| `c12.f7` | 4 KiB | 128 | 66,053 | 2,991,983 | 259.02 MiB | 5.0 blocks, 19.9 KiB (5×) | 4 blocks, 15.8 KiB |

These are exact counts of blocks and bytes for this layout. They say nothing
about latency or request cost, which depend on the store. The sequential
read stays within 1% of the file's size under every profile; small reads and
small edits get cheaper as chunks shrink, and the number of blocks grows in
proportion. That trade is to be settled by measurement on real workloads,
which is why the profile ID carries both numbers and the family can be
compared with one implementation.

### Deltas

```text
{"$type": "vc.cov.fs.x1.delta", "profile": id,
 "basisTree": link, "resultTree": link, "changes": link}
```

`changes` is the root of a Prolly map from paths to edits. An edit is `null`,
which removes the entry at the path, or an entry, which sets it.

- **Keys are byte paths:** the names joined by `0x00`, which no name
  contains. Bytewise key order is then depth-first order: a directory sorts
  immediately before everything under it. A change map is built, read and
  replayed in one pass, and the changes under a directory are one key range.
- **The map is canonical.** It holds an edit exactly where the two trees
  differ, stopping at the first difference on the way down: a removed or
  added directory is one edit, a change of kind is one edit, and two
  directories that differ contribute only the edits under them. A rename is
  a removal and an insertion; the moved directory is linked, not listed. A
  profile, a basis and a result therefore have exactly one delta.
- **The delta of a tree to itself is the empty map,** one block that every
  such delta shares. The record still names its basis and result. `diff`
  checks both directory root blocks even when their CIDs match.
- **Replay is checked.** `apply` checks the profile, basis CID and basis
  directory root block before it reads the change map, even if the map
  is empty. It rejects a map that is not the canonical one for that basis
  (an edit below another edit, an edit that changes nothing, a parent that
  is missing or not a directory), and checks the root it built against the
  declared result. Neither `diff` nor `apply` checks the full closure or
  proves that the store retains it.
- **Composition** of two deltas is the delta from the first basis to the last
  result, not the two maps laid together: an edit that is undone disappears.
- **A change map has one edit for each path that differs.** Trees that link
  to one directory under many paths differ at far more paths than they have
  blocks. `changes` lists the edits lazily and stores nothing, and
  `diff_limited` and `compose_limited` stop at a number of edits.
- The change map does not record when or in what order edits were made.

The source profile has no directory metadata, so a directory never has an
edit of its own beyond being added, removed or replaced. The key of the root
path is reserved for a profile that has some.

### Opt-in timestamp profile

`vc.cov.fs.x2.times.c20.f10` keeps the candidate file layout and commits inode
times as part of tree identity. A time is a signed 64-bit count of seconds
since the Unix epoch followed by a fraction in `0..1_000_000_000`. The record
is the six integers for access, modification and change time, in that order.

- A file or symlink with non-epoch times uses `[4, entry, times]`; the
  existing entry alone is the canonical spelling for three epoch times.
- Every directory, including an empty directory or the root, stores
  `[5, times]` at its empty key. That key is not a name and is not listed.
- In a `vc.cov.fs.x2.delta` record, the empty key edits root times. For any other directory, the
  directory path followed by a single NUL edits its times before its children.
  Adding or moving a directory uses its ordinary link, including its times.

`vc.cov.fs.x2.times.c15.f10` uses 32 KiB leaves, a fan-out of 1,024, and
`[8, times]` for directory times in trees and change maps. The directory
marker distinguishes its roots even when all files fit in one leaf. The
timestamp record and entry rules are otherwise the same.

These records add no links apart from the entry's ordinary content link.
Source projection (including Git export) ignores times. Source-profile trees
and deltas keep their existing encodings.

### Versioning

- Every record has a `$type`, which never changes meaning. Where an index
  node or a delta record belongs, a reader reports a `$type` that this
  format does not define as *unsupported*, since it may be valid under
  another format, and anything else that does not belong as *malformed*.
- A profile ID fixes everything else: entry encoding, name rules, the
  Prolly rule and the file layout. A profile ID never changes meaning, and a
  reader keeps a decoder for each profile it has written.
- A tree is named by a profile and a root. The root is the directory's map
  root, with no wrapper record: any subdirectory is then a tree, and the
  empty directory has one CID. The profile travels with the root, as it does
  in a delta record.
- `x1` marks this generation as experimental. Stable parameters get a new
  generation with new `$type`s and profile IDs, and the `x1` reader stays for
  what was written before.

### Writing a tree out

A tree holds what some destinations cannot: a path longer than a file system
allows, a name that is not UTF-8, two names that differ only in case, an
empty directory where the destination is a Git tree. Writing it out must
refuse, not rename or drop. `project::refusals` lists what a `Destination`
cannot hold, each as a typed `Refusal` at a path, and `project::check` fails
at the first. In the other direction, a name, target or size that the
profile cannot hold is refused where the entry is made.

### What is checked, and when

Three things are kept apart, and each is its own operation:

1. **A hash check:** a block's bytes hash to the CID that named it.
2. **A typed decoding:** the checked bytes are the record, entry or edit
   that belongs where they were reached from. A CID's codec says how to read
   bytes, not that they are well formed.
3. **Trust in equal digests:** two things with the same CID are taken to be
   the same content without being read, when entries are compared, when a
   delta skips an unchanged subtree below the checked root blocks, or when
   a block is stored once. The format does this for BLAKE3 only and admits
   no link under another hash function.

- Every block is hashed against the CID that named it.
- Every directory node, entry, index node and chunk is checked against the
  place it was reached from, as it is read.
- What is not read is trusted. `Tree::verify` and `file::verify` read
  everything.
- A missing block, a malformed block, an unsupported record and an absent
  path are different errors. `Error::missing_block` names the block a store
  lacked, so a replica can say what it needs.
- A root that is not a record CID names no tree, and every operation refuses
  it, also those that read nothing.
- A rejected replay yields no tree and leaves the basis as it was. Directory
  nodes that it stored before it failed may stay in the store; nothing links
  to them.
- Having a record's bytes is not having what it links to: stores find bytes
  by their hash whatever the codec, and the bytes may be there as a file's
  content. `closure::copy` therefore skips only raw blocks that the target
  has, and visits the links of every record.

### Seams for stores and readers

Other layers can use the format without parsing it themselves:

- `closure::decode` checks a block's CID and reads its typed record under a
  profile. `closure::shape` reports just the kind and strong links, each
  with its expected target kind. Neither checks what depends on the block's
  place in a tree or delta; use `Tree::verify` and `apply` for those checks.
- `file::locate` gives, for a range of a file's bytes, the chunk that holds
  each part: its flat CID, its length and the range within it. The index
  nodes on the way are checked and no chunk is read, so a reader that can
  prove part of a block need not fetch whole chunks.

## Laws

For trees `O`, `P`, `Q`, `T`, `U` of one profile:

| Law | Statement |
| --- | --- |
| Replay | `apply(T, diff(T, U)) = U` |
| Identity | `diff(T, T)` has no changes |
| Successive snapshots | `apply(apply(O, diff(O, P)), diff(P, Q)) = apply(O, diff(O, Q))` |
| Revert | `apply(P, diff(P, O)) = O`, and `diff(O, O)` has no changes |
| Composition | `compose(diff(O, P), diff(P, Q)) = diff(O, Q)`, the same record |
| Canonicity | trees with the same paths and entries have the same root |
| Uniqueness | if `apply(T, d) = U` then `d = diff(T, U)` |

[`formal/FsDeltaLaws.lean`](formal/FsDeltaLaws.lean) is a Lean 4 model of
these laws, and `tests/laws.rs` tests them on the encoded trees with
generated inputs. [`formal/README.md`](formal/README.md) says exactly which
statements are proved in the model and which are covered only by tests.

## Tests

| Suite | What it checks |
| --- | --- |
| `tests/golden.rs` | the fixtures below: exact bytes and CIDs |
| `tests/invalid.rs` | what a reader must accept and reject, with the class of each error |
| `tests/laws.rs` | the laws above on generated trees, against a model of the path view; transfer between stores; projection |
| `tests/file.rs` | the file layout against an encoder written from the specification, at every cutoff; flat CIDs and rechunking; edits, with counts of blocks read and stored; malformed files |
| `tests/vectors.rs` | the CID and DRISL vectors of `covalence-lib-dasl`, generated by a Lean model, and the DASL test suite, replayed at this crate's boundary |
| `tests/typed_decoder.rs` | authenticated block records, strong links compared with the DRISL decoder, and refusal of malformed blocks |
| `tests/regression.rs` | delta, replay and file-boundary regression tests |
| `tests/tree.rs`, `tests/delta.rs` | hand-picked cases of trees and deltas |

## Fixtures

[`tests/golden`](tests/golden/README.md) holds a scenario in words, the exact
bytes of every record it produces, and every CID: a tree with a nested empty
directory, an executable, symbolic links, a name that is not UTF-8, a file of
several chunks and a wide directory; a snapshot that edits, changes an
executable bit, renames, removes and attaches a file by its content link; and
a full revert. It also holds maps of several levels, file sizes at each
layout cutoff, and inputs that a reader must reject.

```sh
# This crate must produce the golden bytes and CIDs, and accept or reject
# each of the invalid cases as the fixture says.
cargo test -p covalence-cas-vfs --test golden --test invalid
# So must an implementation that shares no code with it.
python3 -I -B crates/cas/vfs/tests/golden/reproduce.py --check
# Print the tree CIDs and both basis and delta CIDs of each snapshot, then
# rebuild every result on stores that start empty.
cargo run -p covalence-cas-vfs --example acceptance
```

Other crates can build the same trees with the `fixture` feature.

## Limits

- Building or editing a tree takes its edits as a list in memory, and replay
  holds the edits of one directory at a time. Comparing two trees and reading
  a change map are lazy.
- Operations are blocking and use the store's sync methods.
- A file can be resized and patched in place. Inserting or removing bytes in
  the middle shifts every later chunk, and is a new file.
- A few blocks can stand for a very large tree when directories are shared.
  What visits every path then does far more work than it reads: `Tree::walk`,
  `changes` and `project::refusals` are lazy, so that a caller can stop;
  `diff` and `compose` have limited forms; `project::check` cannot be
  stopped. `Tree::verify` and `closure::copy` visit each block once.
- Nothing here mounts a tree, journals edits, or talks to a network.
