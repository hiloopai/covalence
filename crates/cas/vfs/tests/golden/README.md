# Golden fixtures

Portable fixtures for the format in [`../../SPEC.md`](../../SPEC.md): the
inputs in words, the exact bytes of every record, and every CID.

| File | What it is |
| --- | --- |
| `scenario.json` | Input: the acceptance tree, the edits of each snapshot, and which trees and deltas to name. |
| `acceptance.golden.json` | Expected output for `scenario.json`: tree roots, delta records and every block. |
| `layout.json` | Input: file sizes at each layout cutoff, under three profiles. |
| `layout.golden.json` | Expected output for `layout.json`: content links and every block. |
| `prolly.json` | Input: maps large enough to have several levels of nodes, and maps whose leaves end only at 1024 entries. |
| `prolly.golden.json` | Expected output for `prolly.json`: each map's root and shape. One root is the one `covalence-cas-prolly` pins in its own tests. |
| `invalid.golden.json` | Names, entries, files, delta records and change maps that a reader must accept or reject, each with its class of error. |
| `blake3-kat.json` | BLAKE3 known answers, to check a hash implementation before anything else. |
| `reproduce.py` | An independent implementation of the format in Python, an encoder and a reader, written from the specification. It does not call the Rust crate. |

Two programs must agree with the expected output:

```sh
# The Rust crate: encodes the scenario and compares with the golden files,
# and checks that it accepts and rejects what the invalid cases say.
cargo test -p covalence-cas-vfs --test golden --test invalid

# The independent implementation: Python 3, standard library only. It
# encodes the acceptance, layout and map fixtures and compares them with the
# golden files, and reads every invalid case and compares its verdict.
python3 -I -B crates/cas/vfs/tests/golden/reproduce.py --check
```

To regenerate the expected output after a deliberate format change, run the
Rust test with `COVALENCE_FS_BLESS=1`, then run `reproduce.py --check` again:
the two must still agree.

## Report format

`acceptance.golden.json`:

```text
{
  "profile": "<profile ID>",
  "trees":  { "<tree name>": "<root CID>" },
  "deltas": { "<delta name>": {
      "cid": "<CID of the delta record>",
      "basisTree": "<CID>", "resultTree": "<CID>", "changes": "<CID>",
      "edits": [ { "key_hex": "<path key>", "path": "<display path>", "edit": <edit> } ]
  } },
  "blocks": { "<CID>": {
      "kind": "raw" | "record",
      "length": <bytes>,
      "links": [ "<CID>" ],
      "hex": "<the bytes>"
  } }
}
```

- CIDs are in text form.
- `edits` lists the change map in key order. `key_hex` is the path key in hex
  (names joined by `00`). `path` is for people: names joined by `/`, with
  every byte outside `0x20..=0x7e`, and the backslash, written as `\xNN` in
  lowercase hex.
- An `<edit>` is `null` for a removal, or an entry:
  `{"kind": "file" | "executable", "link": "<CID>", "size": <bytes>}`,
  `{"kind": "symlink", "target_hex": "<hex>"}` or
  `{"kind": "directory", "link": "<CID>"}`.
- `blocks` holds every block reachable from a named tree root or delta
  record, following the links of each record. `links` are the outgoing links
  of the block, in encoding order, with repeats. `hex` is present for every
  record and for raw blocks of at most 256 bytes; larger raw blocks are
  described by the scenario and checked by CID and length.

`layout.golden.json`:

```text
{ "cases": [ { "profile": "<profile ID>", "size": <bytes>, "link": "<content link>",
               "height": <index levels, 0 for one raw block> } ],
  "blocks": { ... as above, for every block reachable from a content link ... } }
```

`prolly.golden.json`:

```text
{ "cases": [ { "keys": "all" | "no-leaf-boundaries", "count": <entries>, "root": "<CID>",
               "height": <levels above the leaves>,
               "nodes": [ <number of nodes at each level, leaves first> ] } ] }
```

`invalid.golden.json`:

```text
{ "cases": [ { "what": "<kind>", "name": "<what the case is>",
               "expect": "ok" | "<class of error>", ... inputs ... } ] }
```

| `what` | Inputs | What the reader does |
| --- | --- | --- |
| `name` | `hex` | decides whether the bytes are a name |
| `entry` | `profile`, `hex`: the DRISL bytes of a value | decodes the value as an entry of the profile |
| `file` | `profile`, `link`, `size`, `blocks` | reads and checks every byte of the file of `size` bytes with content link `link` |
| `delta` | `hex`: the DRISL bytes of a record | decodes the record as a delta record |
| `apply` | `profile`, `basis`, `delta`, `blocks`, and `result` when `expect` is `ok` | loads the delta record at `delta` and applies it to the tree of `profile` with root `basis`; the root it builds is `result` |

`blocks` maps the CID of every block the reader's store holds to its bytes
in hex. A block that is linked but not listed is missing on purpose, and so
is a block whose bytes do not hash to its CID.

Each rejected case has one fault, so that readers which check in different
orders agree. The classes of error:

| Class | Meaning |
| --- | --- |
| `name` | the bytes are not a name |
| `entry` | the value is not an entry of the profile; for a file, the link is not of the kind its size requires, or the size is 0 and the link is not that of the empty block, both of which are known before any block is read |
| `malformed` | a block is not DRISL, or is not what the format requires where it was found, including a record of this format of another kind |
| `unsupported` | a record `$type` or a profile ID that this format does not define, where a file index node or a delta record belongs |
| `missing` | the store lacks a block that is needed |
| `hash` | a block's bytes do not hash to its CID |
| `map` | a change map is not a canonical Prolly map |
| `malformed-change` | a change map key is not the key of a path below the root, or a value is neither `null` nor an entry of the profile |
| `profile-mismatch` | the delta is for another profile than the tree |
| `basis-mismatch` | the delta starts from another tree |
| `result-mismatch` | the replay built another tree than the delta declares |
| `invalid-delta:edit-below-edit` | an edit lies under a path that another edit sets or removes |
| `invalid-delta:missing-parent` | a parent of an edited path is absent from the basis |
| `invalid-delta:parent-not-directory` | a parent of an edited path is not a directory in the basis |
| `invalid-delta:remove-absent` | a `null` names a path the basis lacks |
| `invalid-delta:set-equal` | an entry equals the one the basis has at its path |
| `invalid-delta:set-directory-over-directory` | a directory is set where the basis has another directory |
