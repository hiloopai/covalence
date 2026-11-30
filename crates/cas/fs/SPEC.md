# Filesystem trees, files and deltas: format specification

Status: **experimental** (`x1`). Nothing here is a stable identifier yet. The
profile parameters are candidates to be fixed by measurement; see
[Versioning](#10-versioning).

This document is normative. It is written so that the format can be
implemented without reading the Rust code: `tests/golden/reproduce.py` is such
an implementation, and reproduces every golden CID from this text alone.

The key words MUST, MUST NOT and MAY are used as in RFC 2119.

## 1. Conventions

### 1.1 Blocks and CIDs

A *block* is a byte string stored in a content-addressed store under its CID.
This format writes two kinds of block, both named with
[BLAKE3](https://github.com/BLAKE3-team/BLAKE3-specs) (32-byte output):

| Kind | Content | Binary CID (36 bytes) | Text prefix |
| --- | --- | --- | --- |
| raw | any bytes | `01 55 1e 20` ‖ BLAKE3(bytes) | `bafkr4i` |
| record | one [DRISL](https://dasl.ing/drisl.html) value | `01 71 1e 20` ‖ BLAKE3(bytes) | `bafyr4i` |

The four header bytes are CID version 1, the codec (`0x55` raw, `0x71`
DRISL under the `dag-cbor` code), the hash function (`0x1e` BLAKE3) and the
digest length (`0x20`). The text form is the letter `b` followed by the
lowercase, unpadded RFC 4648 base32 of the binary CID.

A *link* is a CID inside a record. Every link in this format MUST be one of
the two kinds above. Which of the two is allowed is stated at each use.

### 1.2 DRISL

Records are DRISL: deterministic CBOR. Every head is the shortest that holds
its argument. This format writes only these values:

| Value | Encoding |
| --- | --- |
| unsigned integer `n` (0 ≤ n < 2^63) | major type 0 |
| byte string | major type 2, then the bytes |
| text string | major type 3, then the UTF-8 bytes |
| list | major type 4 with the item count, then the items |
| map | major type 5 with the pair count, then key, value pairs; keys are text strings, sorted by encoded length and then bytewise, without duplicates |
| link | `d8 2a 58 25 00` then the 36-byte binary CID (tag 42 around a 37-byte byte string) |
| `null` | `f6` |

A head is one byte `major << 5 | n` for `n < 24`; `major << 5 | 24` and one
byte for `n < 2^8`; `| 25` and two big-endian bytes for `n < 2^16`; `| 26`
and four for `n < 2^32`; `| 27` and eight otherwise.

DRISL has more kinds of value than this format writes: the booleans (`f4`
false, `f5` true), the negative integers (major type 1 with argument `n` for
`−1 − n`) and 64-bit floats. A link in DRISL may also carry a SHA-256 digest
in place of the BLAKE3 one (`01 55 12 20` or `01 71 12 20`, then 32 bytes).

A reader works in two steps:

1. It decodes the block as DRISL, within the limits of this format: no
   floats, integers from `−2^63` to `2^63 − 1`, and lists and maps nested at
   most 126 deep. It MUST reject a non-minimal head, an indefinite length,
   map keys that are not text strings, are not sorted or repeat, a text
   string that is not UTF-8, a tag other than 42, a link that is not one of
   the four CIDs above behind a zero byte, a simple value other than `false`,
   `true` and `null`, input that ends early, trailing bytes, and anything
   beyond those limits.
2. It reads the decoded value as what belongs in that place: a record of a
   given `$type`, an entry, an edit. A value that is valid DRISL but is not
   that, such as a boolean where an entry belongs or a link with a SHA-256
   digest, is rejected by the rule for that place.

Either way the block is malformed. An implementation SHOULD say which step
failed.

### 1.3 Notation

`‖` is concatenation. Byte strings compare *bytewise*: lexicographically as
unsigned bytes, a proper prefix before the longer string.

## 2. Profiles

A *profile* fixes every choice that affects a CID. This document defines the
profile family

```text
vc.cov.fs.x1.source.c<chunkBits>.f<fanoutBits>
```

where `chunkBits` and `fanoutBits` are decimal integers without leading zeros,
`0 ≤ chunkBits ≤ 30` and `1 ≤ fanoutBits ≤ 16`. Write `C = 2^chunkBits` (the
chunk size in bytes) and `F = 2^fanoutBits` (the fan-out of a file index
node).

- **Candidate profile:** `vc.cov.fs.x1.source.c20.f10`: 1 MiB chunks, fan-out
  1024. The golden fixture uses it.
- Other parameters name *comparison* profiles, for benchmarks and for tests
  that need many index levels in a few bytes (`c4.f2` is 16-byte chunks with
  fan-out 4).

`source` is the *source-tree* metadata profile (section 5.3). A profile ID
appears in delta records (section 8.1). Trees and files do not embed it: a
tree is named by the pair (profile ID, root CID), and the reader of a tree
MUST know its profile. Section 10 says why.

Everything in sections 3 to 8 is part of every profile in the family. Only `C`
and `F` vary.

## 3. Names and paths

A *name* is a byte string that

- is 1 to 255 bytes long,
- contains neither `0x00` nor `0x2f` (`/`), and
- is neither `.` (`2e`) nor `..` (`2e 2e`).

Names are bytes, not text: a name need not be valid UTF-8, and no
normalization or case folding is applied.

A *path* is a sequence of zero or more names. The empty sequence is the *root
path*. The *path key* of a path is its names joined by a single `0x00` byte;
the root path's key is the empty byte string. Because no name contains
`0x00`, distinct paths have distinct keys, and **bytewise order of path keys
is depth-first order**: a directory comes immediately before everything under
it, and the children of a directory come in bytewise name order.

Documentation and tools print a path with `/` between names. That is a
display form only.

## 4. Files

The content of a file is a byte string of length `S`, `0 ≤ S < 2^63`. It is
stored as one raw block if it fits in a chunk, and otherwise as a tree of
index nodes over fixed-size raw chunks. The *content link* names it.

### 4.1 Layout

1. If `S ≤ C`, the content link is the raw CID of the content. This includes
   the empty file: its link is the raw CID of the empty byte string, and that
   zero-length block is stored like any other.
2. Otherwise cut the content into *chunks*: chunk `i` is bytes
   `[i·C, min((i+1)·C, S))`. Every chunk has `C` bytes except the last, which
   has between 1 and `C`. Each chunk is a raw block. The *level-0 items* are
   the pairs `[length, link]` of the chunks, in order.
3. While the current level has more than one item, group its items in order,
   `F` at a time; the last group has between 1 and `F`. Each group becomes an
   *index node* (section 4.2) holding its items, and the node becomes one item
   of the next level: `[sum of the group's lengths, link to the node]`.
4. The content link is the link of the single item that remains: a record CID.

So a file of `n = ⌈S / C⌉ ≥ 2` chunks has an index of height `h`, the least
`h ≥ 1` with `F^h ≥ n`. A node whose children are chunks is at level 1; a
node whose children are level-`j` nodes is at level `j + 1`; the root is at
level `h`. The child at a given offset is found by arithmetic or from the
recorded lengths, so a read touches `h` index nodes and the chunks it covers.

### 4.2 Index node

```text
{"$type": "vc.cov.fs.x1.file", "children": [[length, link], ...]}
```

- `length` is an unsigned integer: the number of content bytes under the
  child.
- `link` is a raw CID in a level-1 node and a record CID above level 1.

The root and the inner nodes have the same shape, so equal runs of chunks
share index nodes wherever they occur.

### 4.3 Canonical form

Writers MUST produce exactly the layout of section 4.1, so content has one
content link per profile. A reader that knows the profile and the expected
length `S` of a file (from its directory entry) MUST reject:

- a raw content link when `S > C`, or a record content link when `S ≤ C`;
- when `S = 0`, a content link other than the raw CID of the empty byte
  string, which is known without reading a block;
- a raw block whose length is not the length its parent records (`S` for a
  one-block file);
- an index node at level `j` holding `T` bytes (`T = S` for the root) whose
  children are not exactly `⌈T / (C·F^(j-1))⌉` items, each of length
  `C·F^(j-1)` except the last, which has the remainder;
- a child link of the wrong kind for its level;
- a record that is not an index node, or has other fields.

A reader need only check the nodes and chunks it reads: each is checked
against what its parent records. A full verification reads all of them.

Equal runs of chunks share blocks, so a few blocks can stand for a very long
file. A reader bounds the bytes it returns by what was asked for, not by the
blocks it fetched, and a full verification checks a block that occurs several
times once.

### 4.4 Two names for a file's content

A file's bytes can be named in two ways, and the two are different things:

- The **flat CID** is the raw CID of the whole byte stream:
  `01 55 1e 20 ‖ BLAKE3(content)`. It names the bytes, and does not depend on
  a profile.
- A **manifest** is the record CID of the root of a file's index
  (section 4.1). It names an *encoded chunk layout*: the bytes as one profile
  cuts and indexes them. Under another profile the same bytes generally have
  another manifest. They have the same one only where the two layouts
  coincide: the chunk size is the same and the file has no more chunks than
  the smaller fan-out, so that both profiles put them under one node. An
  index node does not record its profile.

The content link of a file of at most one chunk is its flat CID: the file is
stored as that one block. The content link of a larger file is its manifest.
A raw content link is therefore always a flat CID, and a record content link
always a manifest, and an implementation SHOULD give the two distinct types.

Nothing in a manifest states the flat CID of its bytes, and a statement
would not be evidence of it. That a flat CID and a manifest name the same
bytes is established only by reading every byte under the manifest, each
chunk checked as section 4.3 requires, and hashing the stream. Until then the
two are unrelated names. A record of such an association, once checked,
belongs to a layer above this format.

Moving a file to another profile reads its bytes and cuts them again; the
flat CID is the same before and after. A flat block longer than one chunk is
not a file of the profile until it is cut the same way.

### 4.5 Three separate operations

A reader keeps these apart, and each is needed before the next means
anything:

1. **Checking a hash.** The bytes of a block hash to the digest in the CID
   that named it. This says nothing about what the bytes are.
2. **Decoding a type.** The checked bytes are an index node, a map node, an
   entry or a delta record, as the place they were reached from requires
   (sections 4.3, 5.1, 5.2 and 8.1). A CID's codec says how to read bytes,
   not that they are well formed.
3. **Trusting equal digests.** Treating two things with equal CIDs as equal
   content, without reading them: comparing entries, skipping a directory
   that has the same root on both sides of a delta, storing a block once.
   This format does so for BLAKE3 only, and admits no link under another
   hash function, so a hash function without collision resistance, such as
   SHA-1, can never make two different files or directories compare equal
   here. Identifiers of other systems, such as Git object IDs, are held by
   their own adapters and are not links of this format.

Equal digests under different codecs name the same bytes read two ways: as a
raw block, which links to nothing, and as a record, which may link to more.
Having the bytes is therefore not having what the record links to
(section 11).

## 5. Directories

### 5.1 Entries

A directory maps names to *entries*. An entry is a DRISL list whose first
item is its kind:

| Kind | Entry | Fields |
| --- | --- | --- |
| file | `[0, link, size]` | the content link of section 4 and the content length `S` |
| executable file | `[1, link, size]` | as a file |
| symbolic link | `[2, target]` | the target, a byte string |
| directory | `[3, link]` | the record CID of the directory's root (section 5.2) |

- A file's `link` is a raw CID if `size ≤ C` and a record CID otherwise. If
  `size` is 0, it is the raw CID of the empty byte string and no other.
- A symbolic link's `target` is 1 to 4095 bytes without `0x00`. It is kept
  exactly: not resolved, normalized or required to be UTF-8.
- An empty directory is an ordinary entry linking to the empty map.

A decoder MUST reject any other value: another kind, missing or extra items,
a link of the wrong kind, a `size` at or above 2^63.

Two entries are *equal* when their encodings are equal.

### 5.2 Directory as a Prolly map

A directory is a Prolly map from names (the keys) to entries (the values).
Its *root* is the CID of the map's root node. The map format is that of
`covalence-cas-prolly`, restated here so that this document is complete.

**Nodes.** Both are records:

```text
{"$type": "vc.cov.prolly.leaf",   "entries":  [[key, value], ...]}
{"$type": "vc.cov.prolly.branch", "children": [[first_key, count, link], ...]}
```

`key` and `first_key` are byte strings. `count` is the number of entries under
the child, `first_key` the least key under it and `link` its record CID.

**Chunking.** The *level-0 items* are the entries in bytewise key order. To
cut a level `l` into nodes, scan its items in order. An item *ends a node*
when, counting it, the node holds 1024 items; or when the node holds at least
2 items and the first four bytes of `BLAKE3(byte(l) ‖ item key)`, read as a
big-endian integer, are below `2^32 / 64 = 0x04000000`. The item key is the
entry's key at level 0 and the child's `first_key` above. The last node of a
level ends where the items do. Level-0 nodes are leaves; the nodes of level
`l` are the items of level `l + 1`, whose nodes are branches.

**Root.** If a level has exactly one node, it is the root. Otherwise cut the
next level. The empty map is the leaf with no entries.

The root therefore depends only on the entries, not on the edits that
produced them.

**Reading.** A reader MUST reject a map in which a node it reads

- is not exactly one of the two records, with no other field, items of the
  shape shown, and record CIDs as child links;
- has keys that do not strictly increase, is a branch without children, or
  has a `count` below 1;
- does not start at the `first_key`, or does not hold the `count`, that its
  parent records, or has a key at or above the `first_key` of the next child
  of its parent (or of an ancestor, for a last child);
- is a leaf above level 0 or a branch at level 0, the levels being counted
  up from the leaves, which are all at the same depth;
- is not cut where the chunking rule cuts: an item before the last ends a
  node, or the last item of a node that is not the last of its level does
  not;
- is a root branch with a single child, or a leaf without entries anywhere
  but at the root.

So a map is accepted only if it is the one the builder makes of its entries.
A reader need only check the nodes it reads.

### 5.3 What a tree records

The `source` metadata profile records exactly:

- names, as bytes;
- for a file: its content and whether it is executable;
- for a symbolic link: its target bytes;
- directories, including empty ones.

It records nothing else: no owner, group or permission bits beyond the
executable bit, no timestamps, extended attributes, access control lists,
hard-link identity, sparse extents, device nodes, FIFOs or sockets, and no
inode numbers. Two hard links are two files with equal content. A hole reads
as zeros and is stored as zeros. A tree that needs any of these needs another
metadata profile, with its own ID.

## 6. Trees

A *tree* is a directory together with everything under it, named by its root.
A tree is *valid* when every directory under it is a canonical Prolly map
whose keys are names and whose values are entries, and every file is in
canonical form with the length its entry records.

Any directory inside a tree is itself a tree, in the same profile.

**Path view.** The *path view* of a tree maps each non-root path that exists
in it to an *observation*: `file(executable, content link, size)`,
`symlink(target)` or `directory`. Two valid trees in one profile have the
same root exactly when they have the same path view (up to BLAKE3
collisions). The laws of section 9 are stated on path views.

## 7. Reading

A reader MUST treat a block as valid only after checking that its bytes hash
to the CID that named it, and MUST check each block against the context it
was reached from, as sections 4.3, 5.1 and 5.2 require.

- **Lookup** walks one directory per name. A path is *absent* only when a
  verified directory has no such name, or a name on the way is not a
  directory.
- **Listing** a directory yields its entries in bytewise name order.
- **Reading a byte range** of a file verifies the index nodes on the way and
  every chunk the range touches, then returns the bytes. The file's length is
  the one its directory entry records.

A missing block is an error distinct from an absent path and from a
malformed block.

## 8. Deltas

A *delta* records how one tree (the *basis*) becomes another (the *result*).

### 8.1 Delta record

```text
{"$type": "vc.cov.fs.x1.delta",
 "profile": <profile ID, a text string>,
 "basisTree": <link>, "resultTree": <link>, "changes": <link>}
```

All three links are record CIDs: the roots of the basis tree, of the result
tree, and of the *change map*. In DRISL key order the fields are `$type`,
`changes`, `profile`, `basisTree`, `resultTree`.

### 8.2 Change map

The change map is a Prolly map (section 5.2) from path keys (section 3) to
*edits*:

| Edit | Value |
| --- | --- |
| remove the entry at this path | `null` |
| set the entry at this path | the entry, as in section 5.1 |

The key of the root path, the empty byte string, MUST NOT appear. The root
directory has nothing to edit in the `source` profile, where a directory
carries no metadata of its own; the key is reserved for a profile in which it
does.

### 8.3 Canonical changes

The change map from basis `B` to result `R` holds exactly the edits that
`changes(B, R, root path)` emits:

```text
changes(b, r, p):                     -- b, r: directories; p: their path
  for each name n in b or r, in bytewise order:
    let eb = b[n], er = r[n]          -- absent if the directory lacks n
    if eb = er:                       skip
    else if eb and er are directories: changes(dir(eb), dir(er), p·n)
    else if er is absent:             emit (p·n, null)
    else:                             emit (p·n, er)
```

Consequences:

- Both input root blocks MUST be checked in their directory role, even when
  their CIDs are equal. A root block must be a Prolly node with valid names;
  entries in a root leaf must be valid directory entries. Equal entries are
  omitted and equal subtrees below the checked roots may be skipped unread.
- A removed directory is one `null`; an added directory is one entry linking
  to its root; a change of kind is one entry. Nothing is listed under them.
- Two directories with different roots contribute no edit of their own, only
  the edits of their children.
- The edits come out in path-key order, so the map can be built in one pass.
- A rename is the removal of the old path and the insertion of the new one.
- The delta from a tree to itself is the empty map, which every such delta
  shares. The delta record still names its basis and result.
- For a given profile, basis and result there is exactly one delta record, so
  its CID is a function of those three.

The change map does not record the time of capture, the order of the edits
that produced the result, or the old entries.

Comparing two trees does not check their full closures. A root branch check
does not check its children or confirm its height and level-dependent cuts.
Success does not establish that the store retains the trees' blocks.

### 8.4 Applying a delta

To apply a delta to a tree, a reader MUST:

1. check that the delta's `profile` is the tree's and that `basisTree` is the
   tree's root, then check the basis root block in its directory role as in
   section 8.3, before reading the change map, even for an empty change map;
2. replace or remove the entries the change map names, leaving every other
   entry as it is, and keeping directories that become empty;
3. check that the root of the tree it built is `resultTree`.

It MUST reject the delta if any of these fails or if the change map is not
canonical for the basis:

- a key is not the path key of a non-root path, or a value is neither `null`
  nor an entry;
- a key lies under another key of the map (an edit below a replaced or
  removed entry); because of the key order this is the case exactly when a
  key is immediately followed by one that extends it with `0x00`;
- a parent of an edited path is absent from the basis or is not a directory;
- a `null` names a path the basis lacks;
- an entry equals the basis entry at its path, or is a directory where the
  basis also has a directory.

A change map cannot hold two edits for one path: its keys strictly increase,
and a node that breaks this is not a Prolly node.

A rejected replay yields no tree, and the basis is as it was: a tree is a
value. Directory nodes that the replay stored before it failed may stay in
the store. Nothing links to them, and they change what no CID names.

A reader that lacks a block it needs for the replay, of the basis root, the
basis along the edited paths, or the change map, MUST report which block it
lacks.

Replay does not read what the entries of the change map link to: it builds
directories, and a file or a directory that an edit sets is taken by its
link. A replica can therefore replay a delta before it has fetched the new
content, and holds the result's root without all that is under it until it
has. What it still lacks is found by walking the result (section 11).
Replay also skips unchanged descendants not needed for edits. A successful
replay is not proof of closure completeness or retention.

### 8.5 Composing deltas

Two deltas compose when they have the same profile and the first's
`resultTree` is the second's `basisTree`. Their composition is the delta
record from the first's basis to the second's result: its change map is
`changes(B, R)` for those two trees, not the union of the two maps, since an
edit that restores a basis entry must disappear.

## 9. Laws

For valid trees `O`, `P`, `Q`, `T`, `U` in one profile, writing `diff(T, U)`
for the delta of section 8.3, `apply` for section 8.4 and `d1 ; d2` for
section 8.5:

1. **Replay.** `apply(T, diff(T, U)) = U`.
2. **Identity.** The change map of `diff(T, T)` is empty.
3. **Successive snapshots.**
   `apply(apply(O, diff(O, P)), diff(P, Q)) = apply(O, diff(O, Q))`.
4. **Revert.** `apply(P, diff(P, O)) = O`, and `diff(O, O)` has no changes.
5. **Composition.** `diff(O, P) ; diff(P, Q) = diff(O, Q)`, the same record.
6. **Canonicity.** Trees with equal path views have equal roots, however they
   were built.
7. **Uniqueness.** If `apply(T, d)` succeeds and yields `U`, then
   `d = diff(T, U)`.

`formal/` holds a Lean model of the path-view level of these laws.
`tests/laws.rs` tests all of them on the encoded trees. The crate's README
says which are proved and which are only tested.

## 10. Versioning

- **Records carry a `$type`.** A `$type` never changes meaning: a different
  shape gets a different `$type`. Where a file index node or a delta record
  belongs, a reader reports a record with a `$type` that this format does
  not define as *unsupported*, since it may be valid under another format,
  and a record of this format of another kind, such as a map node, as
  *malformed*. Where a map node belongs, the map reader reports anything that
  is not one as malformed.
- **A profile ID fixes the rest:** the entry encoding, the name rules, the
  Prolly rule and the file layout. A profile ID never changes meaning either.
  A reader keeps a decoder for each profile it has ever written.
- **Trees do not embed their profile.** A directory's root is the root of its
  Prolly map, so any subdirectory is a tree and the empty directory has one
  CID. The profile travels with the root: in a delta record, in a snapshot
  receipt, in a typed handle.
- **`x1` marks this generation as experimental.** The `$type`s of sections
  4.2 and 8.1 and every profile ID carry it. When the parameters are fixed, a
  stable generation gets new `$type`s and a new profile ID, and the `x1`
  reader stays for what was written before. No `x1` CID is a stable
  identifier.
- **Earlier formats** are other profiles. The prototype that stored whole-file
  blobs under `{"ty": ..., "link": ...}` entries and pruned empty directories
  is not readable as `x1` and is not rewritten into it in place: converting a
  tree is an import that records both roots.

### 10.1 Identifiers in use

| Identifier | What it names | Status | Section |
| --- | --- | --- | --- |
| `vc.cov.prolly.leaf`, `vc.cov.prolly.branch` | record `$type`: map nodes | as defined by `covalence-cas-prolly` | 5.2 |
| `vc.cov.fs.x1.file` | record `$type`: file index node | experimental | 4.2 |
| `vc.cov.fs.x1.delta` | record `$type`: delta record | experimental | 8.1 |
| `vc.cov.fs.x1.source.c<n>.f<m>` | profile ID | experimental; `c20.f10` is the candidate | 2 |

Raw blocks have the CID prefix `01 55 1e 20` and records `01 71 1e 20`
(section 1.1). No other codec or hash function appears in this format.

## 11. Links and closures

The outgoing links of a record are the links in its DRISL value, in encoding
order. A raw block has none. This needs no knowledge of this format.

- The closure of a **tree** is its directory nodes, the index nodes and chunks
  of its files, and the same for every directory under it.
- A **delta record** links to its change map, its basis and its result. What
  must travel to a replica that already has the basis is smaller: the record,
  the change map, and the closure of each entry in it. Applying the delta
  there rebuilds the result.

A writer SHOULD store a block only after every block it links to, so that a
write that is cut short leaves no block without what is under it.

A copy between stores MUST NOT take a record that the target has as proof
that the target has what the record links to. Stores find bytes by their
hash, whatever the codec, and the bytes of a record may be there because a
file has them as its content; a replica may also hold a root it built by
replaying a delta whose new content it has not fetched. A copy skips a raw
block that the target has, and visits the links of every record.

## Worker metadata (x3)

`vc.cov.fs.x3.worker.c20.f10` uses x2 timestamps and change-map keys. Every
directory, including the root, requires `[7, mode, times]` at the empty key.
A child directory link is the ordinary `[3, root]`; metadata lives only at
that root. Every non-directory is `[6, entry, mode, times]`, even at epoch.
`mode` is an unsigned integer in `0..511`; the file entry's executable tag
must agree with bit 0100, and a symlink requires 0777. Missing metadata,
special bits, or an inconsistent executable tag are malformed. Deltas use
`vc.cov.fs.x3.delta`, with these same values as replacements; even a single
permission-bit change is an edit. Receipts use `vc.cov.ws.x3.receipt`.
Ownership is a mount parameter, not part of a CID. x1 and x2 are unchanged.
