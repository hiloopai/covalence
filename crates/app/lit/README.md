# Literature & Knowledge Arena

Store bibliographic works, notes, distillations, and collections in a
content-addressed store (CAS). A content identifier (CID) names immutable bytes.
Records use the [DASL data model](https://dasl.ing/) and its canonical DRISL
binary encoding. The BDASL profile admits no floating-point values.

An arena cut gives each entity a stable object identity and a number scoped to
the arena's numbering domain. A citation can also pin the content at a
particular cut, which lets readers detect changes to distillation sources.

The application API operates on immutable cuts. A successful batch returns the
new head CID. Callers own durable head publication and any coordination between
writers. Failed writes may leave unreachable blocks in the store.

```
use std::sync::Arc;
use covalence_app_lit::{Arena, BatchManifest, default_domain_id};
use covalence_cas_memory::MemoryCas;

let cas = Arc::new(MemoryCas::default());
let arena = Arena::create(cas, default_domain_id())?;
let batch = BatchManifest::from_yaml("works: []")?;
assert_eq!(arena.commit_batch(batch)?.head(), arena.head());
# Ok::<(), covalence_app_lit::Error>(())
```

## Records and citations

A batch can include all four entity families and explicit relations. Provide
JSON or YAML fields as in the Rust records. Use DASL's JSON link and byte
objects in either format, for example a one-key object with a `$link`
field containing a CID. Use strings for text and signed 64-bit integers for
numeric data. On commit, DOI, arXiv and ISBN identifiers are normalized
before identity lookup. ISBN fields accept digits, spaces and hyphens, and
store digits only. Use ISBN-13 for an edition with an ISBN-10 ending in X.
Multiple matching identities make the batch fail.

Use `ingest_body` for UTF-8 text. A raw body has an inline copy through
16 KiB. For directory bodies, the search and reference projection reads
UTF-8 raw leaves in deterministic traversal order. For artifact directories,
size and digests measure the canonical root directory record. Its links
authenticate the descendant blocks. Byte artifacts larger than 2 MiB use
Xorb chunking.

A note may have zero, one or many targets. Distillations require at least one
pinned source. In bodies, `[[#12]]` and `[[a-slug]]` select existing entities
or entities assigned a number in the same batch. A suffix such as
`@ch7.sec40:p132` adds a location. A slug shared by several entity families
requires a numeric selector. For new or changed targets in the same batch,
the citation may point to an auxiliary cut before inline links are resolved.
This gives even self-references and cycles an immutable binding.

## Derived data and transfer

The twelve ARENA-G3 indexes are Prolly maps. Their headers link the primary
object map and relation set. Replay rebuilds each map and verifies its header
CID, including for empty indexes. Search indexes cover the title, summary,
body, tags and authors of works, notes and distillations. Each whitespace-
separated piece of the query must match in some field. Punctuation separates
words within a phrase: `a-b` requires adjacent words. Text and queries use
Unicode NFD, drop combining marks and lowercase before splitting on characters
that are not alphanumeric. Hit IDs encode the number as eight big-endian bytes.

Verification rebuilds one segment in number order and compares the manifest
CID before opening supplied search files. An incompatible segment format
requires a rebuild. For an old head with `sqlite_index`, call
`Arena::migrate_search` on its trusted store and publish the returned head.
It makes a child commit without reading the old search index.

The first commit builds the Prolly indexes from the full cut. Subsequent
commits edit the affected rows and rebuild the search snapshot
from the full cut. Use `identify_selector` for a point lookup, `lookup_ids`
for an exact index query, or `search_ids` for a word search, then call
`get` to read the matching entities.

Archive import stages blocks in memory before opening and
verifying the imported cut. Plan memory and storage budgets accordingly.

## Ingestion manifests

Use an ingestion manifest to add bibliographic data and text without building
canonical records by hand. Specify `schema: vc.cov.lit.ingest-manifest.v1` in
YAML or JSON. File and directory paths resolve relative to the manifest's
directory. Absolute paths, parent traversal, and symbolic links in an input
path are rejected.

```
use std::{path::Path, sync::Arc};
use covalence_app_lit::{Arena, IngestManifest, default_domain_id};
use covalence_cas_memory::MemoryCas;

let arena = Arena::create(Arc::new(MemoryCas::default()), default_domain_id())?;
let manifest = IngestManifest::parse(r#"
schema: vc.cov.lit.ingest-manifest.v1
works:
  - {slug: mechanics, work_kind: book, title: Mechanics}
notes:
  - slug: equations
    title: Canonical equations
    note_kind: reading_note
    author: reader
    targets: ['mechanics@ch7.sec40:p132']
    body: Check the derivation.
"#)?;
let applied = arena.apply_manifest(manifest, Path::new("."), false)?;
assert_eq!(applied.assigned.len(), 2);
assert_eq!(applied.arena.resolve_selector("#1")?.0, applied.assigned[0].object_id);
# Ok::<(), covalence_app_lit::Error>(())
```

Selectors accept a shared number, slug, hexadecimal object ID, or the
`doi:`, `arxiv:`, and `isbn:` prefixes. Cite an existing entity at the input
head. Cite a new entity at an auxiliary cut with the staged records before
the compiler adds their references. Use `work:<slug>`, `note:<slug>`,
`distillation:<slug>`, or `collection:<slug>` when different families share
a slug. Ambiguous identifiers require a number or object ID.

Use `body_file` for notes or distillations and `guide_file` for collection
guides. `add_items` and `remove_items` update collection membership. Work
memberships in `collections` add items and produce `collects` relations.
Works default to private-reference rights. Notes, distillations, and
collections default to staff-internal rights. Both defaults disallow
redistribution. A dry run validates the candidate in temporary storage and
returns proposed assignments with the input head.

Distillation source checks report metadata drift when bibliographic or
discovery fields change while the material fields stay fixed. Work material
includes its title, kind, abstract, table of contents, and artifact digests.
Refreshing cuts rejects changed material unless forced. Forcing a refresh
clears an artifact digest pin if the corresponding artifact is gone.

## Moria catalogue transfer

`import_moria_dir` reads a Moria `papers/` directory. The import verifies the
declared size, SHA-256 and BLAKE3 of every archived file. The explicit mismatch
option uses the measured values for subsequent exports.

`export_moria_dir` writes the imported work and collection records with their
original JSON, reading notes, guides and file bytes. The output directory
must be absent or empty. Catalogue-level generated indexes and import receipts
are outside the transfer. Original JSON and archived files stay linked from the arena through work
updates and CARv2 transfer. This preserves arbitrary CSL fields, BibTeX,
and extra metadata.
