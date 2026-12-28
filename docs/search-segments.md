# Search segments

Keep a full-text index as a short list of immutable segments in a
content-addressed store (CAS). Each segment is one blob in
[Tantivy](https://github.com/quickwit-oss/tantivy)'s format, behind an API that
shows no Tantivy type. It replaces `covalence-sqlite-search`.

[`crates/cas/search`](../crates/cas/search/README.md) implements the interface,
stored formats, delete and merge rules. See also the
[Python examples](../crates/python/README.md#search).

## Why segments

A row for each posting in a Prolly map suits lookups, ranges and sync, but not
text search. One document changes hundreds of terms, and each rewrites a leaf
and its path. A common word costs one read after another. An index can be
rebuilt from its source, so it gains little from a root that does not depend on
history. Search engines write new segments and merge them in tiers instead.

| Idea | From | Here |
| --- | --- | --- |
| One object for each segment, with a directory at its end | [Quickwit splits](https://github.com/quickwit-oss/quickwit/blob/main/docs/internals/split-format.md) | [`bundle`](../crates/cas/search/src/bundle.rs) |
| A list of segments is a commit | Lucene `SegmentInfos`, [Lance manifests](https://lance.org/format/table/) | `Manifest` |
| Deletes mark documents. New deletes are joined to old ones in a new snapshot | Lucene live docs, [Bleve scorch](https://github.com/blevesearch/bleve/blob/master/index/scorch/README.md) | `Segment::deleted` |
| Deletes that arrive during a merge are carried into its output | Lucene `IndexWriter.commitMergedDeletesAndUpdates` | `SegmentStore::apply` |
| Merge segments of similar size | Lucene `TieredMergePolicy`, Tantivy `LogMergePolicy` | `Policy` |
| Storage is a trait below the engine | Tantivy `Directory` | private, over a bundle's files |

What differs: a root is a value, so nothing here holds a lock, runs in the
background, or knows which root is current.

## Interface

```text
SegmentStore::new(cas, cache_bytes)              default engine and settings
SegmentStore::with_engine(cas, cache_bytes, engine)
    .create(schema)            -> Root
    .append(root, batch)       -> Root            deletes, then adds
    .compact(root, policy)     -> Option<Root>    at most one merge
    .merge(root, policy)       -> Option<Merge>   the slow half of compact
    .apply(root, merge)        -> Option<Root>    the fast half, on any later root
    .open(root)                -> Snapshot
    .blocks(root)              -> set of CIDs
Snapshot.search(query, order, limit, after) -> hits
```

| Module | Owns |
| --- | --- |
| `document`, `query` | `Schema`, `Document`, `Batch`, `Query`, `Sort`, `Position`, `Hit`, and their limits |
| `manifest`, `deleted`, `bundle` | the stored bytes |
| `policy`, `merge` | what to merge, and how a merge meets a newer root |
| `store` | blobs, open segments, and the order of writes |
| `engine` | the `Engine` trait: `build`, `open`, `find`, `merge`, `search` |
| `tantivy` | `DefaultEngine` and its settings; the only code that may name a Tantivy type |

Choices that are easy to undo by accident:

- **Only text fields are declared.** They need lengths and positions for
  ranking. Terms and integers take any name at any time, so a new field needs
  no new index.
- **Callers pass words.** Tokenizers differ between applications, and a
  tokenizer is part of the format of every segment it has touched.
- **A delete is a query.** One evaluator finds what to show and what to remove.
  An added document replaces the one with its ID.
- **The payload is opaque.** It holds what a hit must show, and enough to index
  the document again. Links in it are not followed.
- **Only words, phrases and word prefixes score.** Filters never change a rank.
- **No current root, position or version is stored.** The caller keeps its
  position beside the root in its own record, so one swap moves both.

This reuses `Cas`, `CasExt::get_facts` (one checked batch, which stores may
overlap), `record::Record` and `Reference`, and `MemoryLruCache` for open
segments. A local disk cache is a `VerifiedCas` with a `StoreCache` under the
store.

### Changing the engine

`Engine::FORMAT` is stored with each segment. Tantivy writes its full version
into every file, so the name is `tantivy-` and that version.

- **Upgrade Tantivy:** change `FORMAT` and rebuild. If rebuilding costs too
  much, let `readers` also accept the last format while Tantivy still reads it.
  Merges then rewrite old segments.
- **Tune it:** `DefaultEngine` has the writer memory, compression level, payload
  block size and block cache. A segment can be read and merged under any
  settings, so they are not in the manifest. Changing a default that changes bytes
  breaks the pinned CIDs, and needs a new `FORMAT`.
- **Ranking:** Tantivy fixes BM25's `k1` at 1.2 and `b` at 0.75. `Query::Boost`
  weighs fields and words. Other values need another engine.
- **Another engine:** implement `Engine` and pass the same contract tests.

## Stored formats

`tests/format.rs` pins both.

**Manifest**, DRISL, `vc.cov.search.index.v1`:

```text
{ "$type": "vc.cov.search.index.v1",
  "schema": { "text": [name, ...] },
  "segments": [ { "blob": link to a raw block, "format": text, "size": bytes,
                  "docs": count, "deleted": bytes, absent if none }, ... ] }
```

- `deleted` lists document numbers as gaps, about a byte for each. It is in the
  manifest so that a cold search needs one blob for each segment and no more.
- With the default policy, at most a fifth of a segment stays deleted. A full
  256 MiB segment of the [measured documents](#measurements) could then hold
  about 200 KB of numbers. Lower `max_deleted_percent` before that matters.

**Bundle**: files, a directory of names and lengths, its length, and 8 bytes of
magic with a version. [`bundle`](../crates/cas/search/src/bundle.rs) has the table.

Version 1 is read whole. That is one checked read, and the store's own checks
apply. A reader could fetch the directory and then ranges, but it would need
about 50 reads for each segment, and `get_range` does not check bytes against
their CID. When an index outgrows local disk, add version 2 with a *hotcache*,
Quickwit's copy of the parts that every query reads, and read ranges through
[`covalence-cas-checked`](../crates/cas/checked/README.md).

## Merges and deletes

A merge of large segments takes seconds. Meanwhile others can publish roots with new documents and
new deletes. Publishing the merge as it was made would lose the documents and
bring back the deleted ones.

1. `merge` reads a root and writes one segment. It keeps its inputs as they
   were. No root changes.
2. `apply` reads the current root. It finds each input by content: the same
   blob, with at least the deletes that the merge already dropped.
3. A number deleted since then moves to the output: count the documents that
   were live before it in the inputs. No segment is read, because engines keep
   documents in input order.
4. Inputs leave the list, the output joins it, and all else stays.
5. The caller publishes by compare-and-swap. If the head moved again, repeat
   from step 2. The merged segment is still good.

If an input is gone, another merge took it, and this merge is dropped. That
inference holds because **only merges remove segments**. `append` leaves a
segment in the list even when all of it is deleted, and readers skip it.

A single writer needs none of this. It calls `append`, then `compact`, then
publishes once. Merging 32 MB took 0.6 s, so lower `max_bytes` or merge in
another process if a pause of a few seconds matters.

### Model

[`SearchSegments.tla`](../crates/cas/search/formal/SearchSegments.tla) has
writers and mergers that compete for one head. An ordered log applied to a plain
set of documents is the specification.

| Property | Says |
| --- | --- |
| `Exact` | Every published root holds what the log says at its position, each document once |
| `Forward` | The head never goes back |
| `Lands` | A merge is lost only to another merge, however many appends it met |
| `CatchesUp` | Merges never keep the log from being indexed, if each process keeps running |

[`check.sh`](../crates/cas/search/formal/check.sh) runs TLC 1.7.4, then weakens
one rule at a time and requires a counterexample:

| Rule removed | Result |
| --- | --- |
| Publish only if the head has not moved | the head goes back |
| Carry later deletes into the output | deleted documents return |
| Keep segments that were added since | documents are lost |
| An input must have the deletes that the merge dropped | a document is lost or returns |
| A move copies documents from the root that it changes | an old version returns |
| A merge must remove a segment or a deleted document | writers can wait for ever |

- Bounds: 3 documents, 3 operations, 2 audiences, 2 writers and 2 mergers, with
  any choice of inputs (11,982,628 states). `Lands` and `CatchesUp` use 1
  writer and 1 merger (290,100 states). A run with 4 operations, 1 audience,
  1 writer and 2 mergers also passed (50,400,020 states).
- This is a bounded search, not a proof for all sizes. It assumes that the
  caller's compare-and-swap never accepts an old version, as
  [`covalence-cas-refs`](../crates/cas/refs/README.md) promises, and that the
  engine keeps documents in order.
- `tests/model.rs` runs random schedules of the same steps on the Rust code.
  Removing the carry, the renumbering or the deletes check makes it fail.

## Moving a subject between groups

Suppose documents belong to subjects, each subject belongs to one group of
readers (a *Space*), and a subject moves. Its documents are in immutable
segments, under the old Space's term.

**Answer: replace them, in one batch.** The caller searches for the subject,
changes the term, and appends the documents again:

```text
old   = Query::Term { name: "subject", value: subject }
hits  = store.open(root).search(old, by ID, everything)
root' = store.append(root, delete: [old], add: hits with the new Space)
```

- One root has the old state and the next has the new one. No reader finds the
  subject in both Spaces or in neither.
- **Read and append at the same root.** If publishing fails, start again. The
  model's `MoveReads` shows an old version returning otherwise.
- The payload must be enough to index the document again. If it is not, read
  the documents from their source.
- Documents that must not move, such as one reader's private notes, stay out of
  the query with `Not`.
- Nothing in this crate knows what a Space is.

| Option | For | Against |
| --- | --- | --- |
| **Replace in one root** | Atomic. No new concept. Searches cost the same after any number of moves | Writes the subject again: 1,000 documents took 40 ms and 379 KB, 10,000 took 0.4 s and 3 MB |
| One root for each Space | Word counts are for one Space. Dropping a Space is dropping a root | A search over 16 Spaces opens 16 indexes. A move changes two roots, so both need one shared record to swap |
| A map from moved subjects to Spaces, joined to each query | A move writes a few bytes | Every query grows with the number of moves. A merge cannot fold the map in: segments hold terms, not documents, so it must index them again anyway |
| Filter hits after the search | Nothing to move | Pages come back short, and counts and timing show what the reader may not see |

One root for each Space needs nothing more from this crate, so an application
can choose it later. Choose it if word counts must not cross Spaces: in a shared
root, how rare a word is in one Space can change the order of hits in another.

A move or a delete hides text at once but does not erase it. The old segment
keeps its bytes until a merge drops them and its old roots are collected.

## Garbage collection

`blocks(root)` needs one read. What an old root needs and no kept root does can
go: `blocks(old) - blocks(kept)`. Two short lists replace a walk of every tree.

- **Stores with scopes** (memory, SQLite): `pin` the new root, `unpin` the old
  one, then `gc`. The links in the manifest do the rest.
- **Other stores:** the owner of the store erases, after searches and pages that
  still use old roots have ended. Compare with the roots that are current *then*.
- **A retired segment can come back.** Equal calls make equal bytes, so a writer
  may store a blob again just before it is erased. Erase exact versions, or
  stop writers first. [`Reclamation.lean`](../prototypes/cas-provider-laws/Reclamation.lean)
  has the rule and a counterexample.
- A writer that loses a race leaves blocks that no root has. Collect those by age.

## Measurements

Run the 100,000-document study with
`cargo run --release -p covalence-cas-search --example study`. It reports
elapsed nanoseconds, store calls and bytes for a merge, cold and warm top-ten
search, moving 10,000 documents and single-document appends. Cold means a new
reader over the same memory store. `cargo bench -p covalence-cas-search --bench search`
tracks cold and warm reads on a smaller two-word document shape.

### Prototype results


From a prototype of the engine on Tantivy 0.27.0 with default `Policy` values,
in memory on one machine. The corpus is synthetic: 100,000 documents of about
50 words from a 10,000-word vocabulary, each with its text as payload (53 MB).
The prototype is not in this repository, and its counts use a manifest estimate.

| | Result | Gate |
| --- | --- | --- |
| Build in batches of 1,000 | 5.8 s, 85 MB written, 29 MB live, 9 segments | |
| Append 1 document, mean of 2,000 | 38 KB, 3.6 ms, at most 1.3 MB | under 200 KB |
| Replace 1 document, mean of 2,000 | 49 KB, 3.8 ms, at most 0.5 MB | under 200 KB |
| Append 100 documents, mean of 100 | 151 KB, 11 ms | |
| Cold search, 6 segments | 7 reads | 1 + segments |
| The same by ranges | 306 reads, 5.5% of the bytes | |
| Word in every document, best 10 | 2.2 ms | |
| Same hits and order in one merged segment | yes, for 9 kinds of query | |
| Same bytes from two processes | yes, for a build and a merge | |

## Python

`covalence.search`, over `crates/python/src/search.rs`. Index and store operations
release the interpreter lock.

```python
class SegmentStore:
    def __init__(self, cas: Cas, *, cache_bytes: int = 256 << 20, engine: Engine | None = None) -> None: ...
    def create(self, text: Sequence[str]) -> Cid: ...
    def append(self, root: Cid, *, add: Sequence[Document] = (), delete: Sequence[Query] = ()) -> Cid: ...
    def compact(self, root: Cid, policy: Policy | None = None) -> Cid | None: ...
    def merge(self, root: Cid, policy: Policy | None = None) -> Merge | None: ...
    def apply(self, root: Cid, merge: Merge) -> Cid | None: ...
    def open(self, root: Cid) -> Snapshot: ...
    def blocks(self, root: Cid) -> frozenset[Cid]: ...

class Snapshot:
    def search(self, query: Query, *, order: Sequence[Sort], limit: int, after: Position | None = None) -> list[Hit]: ...
```

- `Policy` and `Engine` take keywords. Their defaults and checks are the Rust ones.
- `Query` has one static method for each variant, and `&`, `|` and `~`.
- `Document` takes text as lists of words, or of `(word, position)`.
- `Position` can be built from its keys and ID, so callers can put it in a token.
- `Error::Input` is `ValueError`. `Store` maps as it does elsewhere, and
  `Missing` is `StoreError`. `Bundle`, `Format` and an invalid manifest are
  `IntegrityError`.

## Archive migration

`lit` builds the index in one batch in object-number order. Its
`vc.cov.lit.search.v1` record links the source object map and the search
manifest. Import checks the segment format, rebuilds the index in isolated
storage and compares manifest CIDs before using supplied files. The old
`sqlite_index` field is only for [migration](../crates/app/lit/README.md#derived-data-and-transfer).

## Verification

- `tests/contract.rs` compares queries, ordering, pagination, merges and
  deletes with a scan. `tests/model.rs` runs the same schedules on both engines.
- `tests/format.rs` and the Python wheel tests pin the same built and merged
  segment CIDs. Changing those bytes requires a new format and a rebuild.
- `tests/writes.rs` interrupts each write before and after storage and checks
  retries. It also bounds mean bytes written for 1,000 single-document appends
  with compaction on top of 100,000 documents.
- The Search model workflow runs `formal/check.sh` with the pinned TLC jar.
  The [spec drift rules](../formal/spec-drift.toml) guard shared manifests
  and lockfiles but do not track the search implementation against a Lean
  theorem. The search model is TLA+, not Lean.
