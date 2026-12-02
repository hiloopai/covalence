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
CID, including for empty indexes. Search snapshots use SQLite FTS5 across
works, notes, and distillations. Verification rebuilds the SQLite file and
requires its CID to match. A different SQLite version or build configuration
can produce different bytes for the same data. Search hit IDs encode the
shared number as eight big-endian bytes.

Each commit rebuilds the projections and search snapshot from the full
current state. Archive import stages blocks in memory before opening and
verifying the imported cut. Plan memory and storage budgets accordingly.
