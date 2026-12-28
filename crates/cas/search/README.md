# Search segments

Full-text search over immutable segments in a content-addressed store. Each
change makes a new root and leaves the old one as it was.

Status: experimental. Build indexes again from source when the segment format changes.
Open only roots from trusted writers; verifying a CID checks bytes, not file structure.

## Terms

- A content-addressed store (CAS) keeps bytes under a key computed from the
  bytes: anything that implements `covalence_cas_trait::Cas`.
- A [CID](https://dasl.ing/cid.html) is such a key: a hash function and the
  digest of the bytes.
- [DRISL](https://dasl.ing/drisl.html) is a CBOR encoding in which equal values
  have equal bytes.
- A **segment** is a set of documents, indexed once and never changed. It is
  one blob.
- A **root** is the CID of a [`Manifest`]: the segments of an index, and which
  of their documents are deleted.

## Example

```rust
use covalence_cas_memory::MemoryCas;
use covalence_cas_search::{
    Batch, DocId, Document, Policy, Query, Schema, SegmentStore, Sort, words,
};
use covalence_cas_trait::Cas;

let store = SegmentStore::new(MemoryCas::default().into_dyn(), 256 << 20);
let root = store.create(Schema::new(["title", "body"])?)?;

let mut note = Document::new(DocId::new("note/1")?);
note.text.insert("body".into(), words(["beans", "peas", "squash"]));
note.terms.insert(("shelf".into(), "garden".into()));
note.ints.insert(("time".into(), 1_700_000_000));
note.payload = "Beans, peas and squash".into();
let root = store.append(root, &Batch { add: vec![note], ..Batch::default() })?;
let root = store.compact(root, &Policy::default())?.unwrap_or(root);

let query = Query::All(vec![
    Query::Word { field: "body".into(), word: "peas".into() },
    Query::Term { name: "shelf".into(), value: "garden".into() },
]);
let hits = store.open(root)?.search(&query, &[Sort::Score], 10, None)?;
assert_eq!(hits[0].payload, "Beans, peas and squash");
# Ok::<(), covalence_cas_search::Error>(())
```

## Settings

| Value | Sets |
| --- | --- |
| [`Policy`] | when segments merge: tier width, size bounds, share deleted |
| [`DefaultEngine`] | how segments are written and read: writer memory, compression, payload blocks |
| `cache_bytes` | how many bytes of segments a store keeps open |

All have defaults except `cache_bytes`. None is stored in a root, and none changes
which documents match, so they can differ between calls and processes. To
replace the engine itself, implement [`Engine`].

## What the caller does

- **Name the current root.** Publish with a compare-and-swap, such as
  `covalence-cas-refs` has. If it fails, start again from the new root. A
  finished [`Merge`] can be kept and applied to it instead.
- **Split text into words.** The index matches them exactly.
- **Decide who may see what.** Put the audience in a term and add that term to
  each query. Do not give readers the store: segments hold the words and
  payloads of every audience, and of deleted documents until they are merged
  away and their old roots are collected.
- **Keep a position.** Store how far you have read your source in the same
  record as the root, so that one swap moves both.

## Guarantees

- A root answers the same for as long as its blocks are kept.
- A merge never changes which documents match. Deletes and documents that
  arrive while it runs are kept, whichever is published first.
- [`Cas::pin`](covalence_cas_trait::Cas::pin) and other walks over DRISL links
  reach every block of a root. [`SegmentStore::blocks`] lists them from the
  manifest alone.
- Equal calls make equal roots for one segment format and equal [`DefaultEngine`]
  settings. Equal documents added in different batches do not.

[`formal/SearchSegments.tla`](https://github.com/hiloopai/covalence/blob/main/crates/cas/search/formal/SearchSegments.tla)
models appends, deletes, moves and merges by competing processes.
`tests/model.rs` runs random schedules of the same steps on this crate.
