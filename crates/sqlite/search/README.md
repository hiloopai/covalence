# covalence-sqlite-search

Full-text search over an allowlist of text fields, in a local SQLite index
that publishes read-only snapshots to a content-addressed store.

Status: experimental. This is a first slice: one index, kept up to date by
the caller, and its snapshots. The API may change.

## Terms

- A content-addressed store (CAS) keeps bytes under a key computed from the
  bytes: anything that implements `covalence_cas_trait::Cas`.
- A [CID](https://dasl.ing/cid.html) is such a key: a hash function and the
  digest of the bytes.
- [DASL](https://dasl.ing/) is the data model of the records that
  `Schema::project` reads.
- [FTS5](https://www.sqlite.org/fts5.html) is SQLite's full-text search
  module. The index is a
  [contentless](https://www.sqlite.org/fts5.html#contentless_tables) FTS5
  table: it keeps the tokens that match, not the text they came from.

## Example

```rust
use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;
use covalence_lib_dasl::Value;
use covalence_sqlite_search::{
    Change, Checkpoint, DocId, Index, Outcome, Query, Schema, Snapshot, SnapshotOptions, Update,
};

let schema = Schema::new(["title", "body"])?;
let mut index = Index::open_in_memory(schema.clone())?;

// A put names the source record's CID and its projected text.
let source = Value::Map([
    ("title".to_owned(), Value::String("Seed catalogue".into())),
    ("body".to_owned(), Value::String("Beans, peas and squash".into())),
    ("owner".to_owned(), Value::String("never indexed".into())),
].into());
let put = Update {
    id: DocId::new([1; 32])?,
    seq: 1,
    change: Change::Put {
        source: source.cid()?.into(),
        document: schema.project(&source)?,
    },
};
let checkpoint = Checkpoint { seq: 1, source: Value::Integer(1).cid()?.into() };
assert_eq!(index.apply(checkpoint, [put.clone()])?, [Outcome::Applied]);
// Replaying it changes nothing.
assert_eq!(index.apply(checkpoint, [put])?, [Outcome::Unchanged]);

let hits = index.search(&Query::words("peas"), 10)?;
assert_eq!(hits[0].id, DocId::new([1; 32])?);
assert!(index.search(&Query::words("indexed"), 10)?.is_empty());

// Publish a snapshot, and search it read-only.
let cas = MemoryCas::default().into_dyn();
let cid = index.snapshot(&*cas)?;
let snapshot = Snapshot::open(cas, &cid, SnapshotOptions::default(), schema)?;
assert_eq!(snapshot.search(&Query::words("peas"), 10)?, hits);
assert_eq!(snapshot.checkpoint()?, Some(checkpoint));
# Ok::<(), Box<dyn std::error::Error>>(())
```

[`examples/object_index.rs`](examples/object_index.rs) keeps an index in step
with `covalence-cas-object-index` snapshots by diffing their Prolly object
maps, and publishes to a `covalence-cas-sqlite` store. `cargo test` runs it.

## Projection

A `Schema` lists the fields that are indexed, at most 32, and a tokenizer.
`Schema::project` reads only those keys of a DASL map: other keys are
dropped unread. An allowlisted field must be a string, null or absent; any
other value fails with `Error::Projection` rather than being skipped.
`Schema::document` builds the same `Document` from name and text pairs, for
sources that are not DASL.

## Identity and versions

- A document is named by a `DocId`: 1 to 256 bytes the caller chooses, such
  as a 32-byte object ID. It keeps one row from the first time the index sees
  it, through edits, deletion and recreation.
- Each `Update` has a sequence number, `seq`, that orders the changes to
  that document; larger is newer. A put also names the CID of its source
  record. The index stores both.

`Index::apply` compares each update with what the index holds:

| The index holds         | Update `seq` is larger | Equal                                          | Smaller |
| ----------------------- | ---------------------- | ---------------------------------------------- | ------- |
| nothing                 | `Applied`              | —                                              | —       |
| a live document         | `Applied`              | `Unchanged` for the same source, else conflict | `Stale` |
| a tombstone (deleted)   | `Applied`              | `Unchanged` for a delete, else conflict        | `Stale` |

- A put replaces the document's text. A delete removes it and keeps a
  tombstone with the document ID and delete sequence number. A put newer
  than the tombstone recreates the document.
- Stale updates are ignored, so changes may arrive out of order: a put that
  arrives after a newer delete does not bring the document back.
- `Unchanged` compares `seq` and the source CID only. The index cannot
  compare text it does not keep.
- A conflict, `Error::Conflict`, means two different changes claim one
  version. The whole batch is rolled back.
- Updates to one document within a batch see each other, in order.

## Checkpoints

Each batch carries a `Checkpoint`: a position in the caller's source and the
CID of the source state there, stored in the same transaction as the batch.
It never goes back: a smaller `seq` fails with
`Error::CheckpointRegressed`, and the same `seq` with another CID with
`Error::CheckpointConflict`, and the batch is rolled back. Reusing an identical
checkpoint is allowed. Each update is still checked by document and sequence
number. The caller ties the batch to its checkpoint and decides what to replay.

## Queries and results

- `Query::words` requires every whitespace-separated word, each quoted so
  that FTS5 operators in user text are only text.
- `Query::raw` passes FTS5 syntax through. Use it only with trusted expressions,
  even when using `Query::in_fields`. A malformed expression fails with
  `Error::Sqlite`.
- `Query::in_fields` adds an FTS5 column filter. Use `Query::words` with
  untrusted text so it cannot change the filter.
- Results are live documents only, ordered by SQLite's `bm25`, then by ID
  bytes. They carry the ID, `seq` and source CID: the text is not stored.

Tokenizers are SQLite's built-in `unicode61` with `remove_diacritics 2`
(the default), and `porter` over it. The tests check case folding,
diacritics and Porter stemming only with the SQLite that
`covalence-lib-sqlite` bundles, 3.53.2 at the time of writing. Rankings and
tokens may differ with another SQLite.

## Snapshots

`Index::snapshot` merges the full-text index with FTS5's `optimize`, copies
the database with `VACUUM INTO`, and puts the copy in a store as one blob.
`Snapshot::open` opens that CID read-only through `covalence-sqlite-cas`,
with its `Options` for how far the store is trusted (re-exported here as
`SnapshotOptions`). Opening checks the search object names and stored format,
fields and tokenizer. A snapshot keeps the index's checkpoint, which records
the source position the caller supplied.

- The snapshot is a plain SQLite file; there is no other format.
- Tombstones retain document IDs and delete sequence numbers in snapshots.
  Earlier snapshots retain their original contents for as long as the store
  keeps them.
- Text of fields outside the schema never reaches it. The tests check that
  tokens of deleted and replaced text are not in its bytes after the merge.
- The tokens of live text are in its bytes, readable by anyone who can
  read the snapshot. Contentless means the text is not stored, not that its
  words are secret.
- Two indexes with the same documents can make different bytes, so
  different CIDs. A CID names a snapshot, not a set of documents.

## Runtime support

| Path                                                | Status                                                                                                                                       |
| --------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------- |
| Native targets with `covalence-lib-sqlite`'s SQLite | Supported. Opening checks for FTS5 and SQLite 3.43.0 or later, for `contentless_delete`, and fails with `Error::Unsupported` otherwise.        |
| Snapshots read from any `Cas`                       | Supported with every verification mode `covalence-sqlite-cas` supports. Tested: whole download from a SQLite store, manifest-checked ranges. |
| WebAssembly, browsers                               | Not supported: `covalence-lib-sqlite` is native only.                                                                                         |
| Python and JavaScript bindings                      | None yet.                                                                                                                                    |
| ICU, language-specific or custom tokenizers         | Not supported.                                                                                                                               |
| Snippets and highlights                             | Not supported: they need the text, which a contentless table does not keep.                                                                 |

## Limits

- The caller computes updates and their order. The index keeps tombstones for
  deleted documents until they are recreated.
- The live index file is a local SQLite file. Until `Index::snapshot`
  merges it, deleted text's tokens can remain in it, and SQLite free pages
  can keep old bytes.
- A snapshot is built in a temporary file and read whole into memory before
  it is stored, so it needs that much memory and disk.
- Projected text is not limited in size.
- `seq` values above `i64::MAX` fail with `Error::Sequence`.
