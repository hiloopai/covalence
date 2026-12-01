# SQLite content-addressed stores

A content-addressed store (CAS) finds bytes by their hash. A content identifier
([CID](https://github.com/multiformats/cid)) records a codec and a
[multihash](https://github.com/multiformats/multihash): the hash function and
digest. These stores ignore the codec when finding bytes; checked reads verify
the requested multihash. Their information and statistics use
[DASL](https://dasl.ing/) values, whose binary encoding is DRISL.

Two implementations are available:

- `SimpleSqliteCas` is the original uncompressed store, including its SHA-256
  indexing policy, incremental byte ranges, and existing database format.
  `SqliteCas` remains an alias. Existing Rust and Python callers keep their
  behavior; Python also offers `Cas.sqlite_simple()`.
- `FossilCas` uses integer artifact IDs, compressed fulltexts, Fossil's delta
  decoder, and a separate binary multihash index. Puts return raw BLAKE3 CIDs.
  It writes fulltexts only; automatic delta selection is future work. Python
  offers `Cas.fossil()`.

```rust
use covalence_cas_sqlite::FossilCas;
use covalence_cas_trait::{Cas, Get, Put};
use covalence_lib_cid::{Cid, Multicodec};

let store = FossilCas::open_in_memory()?;
let cid: Cid = store.put("hello".into())?;
assert_eq!(store.get(&cid)?.unwrap(), "hello");
let sha1 = store.put_as("hello".into(), Multicodec::SHA1)?;
assert_eq!(store.get(&sha1)?.unwrap(), "hello");
assert!(store.has(&cid)?);
# Ok::<(), covalence_cas_trait::Error>(())
```

`FossilCas::put_as` and `index_hash` support BLAKE3, SHA-1, SHA-256 and SHA3-256.
Hash aliases reference one payload. SHA-1 hashes exactly the stored bytes; a
Git blob's SHA-1 requires storing the complete `blob <length>\0<payload>`
preimage and relabelling its CID as `git-raw`. A payload-only Git digest would
need a distinct hash scheme: it must not share the raw SHA-1 index. SHA-1 is
not collision resistant and is provided for legacy interoperability.

## Fossil compatibility

Native compressed stores are **not Fossil repositories**. They share
[Fossil's artifact compression and delta formats](https://fossil-scm.org/home/doc/trunk/www/fileformat.wiki),
but use a versioned Covalence schema without Fossil's UUID or history tables.
BLAKE3 hashes never occupy Fossil's SHA3-256 UUID namespace.

`FossilCas::open_repository(path)` opens a real Fossil repository read-only.
It reads SHA-1 and SHA3-256 artifact IDs directly, including compressed
fulltexts and chained deltas. `index_hash(Multicodec::BLAKE3)` explicitly scans
available artifacts and builds an in-memory index for that handle; reopening
loses those aliases. It does not alter the repository. Puts are unsupported.
Python offers `Cas.fossil_repository(path)` for direct native-hash reads.

Phantoms and missing delta bases return no bytes. Private and shunned artifacts
still stored locally are readable: this is raw local artifact access, without
Fossil's checkout, sync, or access-control policies. `has` and sizes consult
only the requested row's metadata; a missing base can therefore make `get`
return `None` after `has` returned true. Corruption, delta cycles, bad checksums
and decoding limit violations return backend errors.

The default decoding limits are 64 MiB per inflated program or fulltext and
128 delta links; stored payloads allow another 1 MiB for compression overhead.
`with_limits` changes them. Full reads and ranges reconstruct
the whole artifact; sizes and existence checks avoid decoding. Each read uses
a SQLite transaction so external changes cannot split its delta-chain view.
Native file stores use WAL and `synchronous = NORMAL`. One mutex protects one
connection, and async operations block.

The simple and compressed formats have separate constructors. Opening an old
simple database as a compressed store fails before changing its schema or
journal mode. To copy data, read checked facts from the old store and put them
into the new one; there is no implicit migration.

`SimpleSqliteCas::open_read_only(path)` and `FossilCas::open_read_only(path)`
open existing native stores without database write access. They validate the
existing format without creating tables, changing journal settings, or writing
metadata. Puts, persistent indexing, and changing a simple store's id return
`Error::Unsupported`. Simple stores preserve their recorded SHA-256 policy;
reads consult existing aliases even under `OnDemand`. Actual Fossil repositories
use `open_repository`, whose explicit in-memory indexing remains available.
SQLite may use or create WAL coordination files beside a read-only main
database, for example when another connection is writing to it.

## Reading active Fossil repositories

The repository reader uses SQLite's normal locking and change detection. Each
read reconstructs its delta chain in one transaction, so committed changes
between fulltext and delta storage become visible between reads. Later
operations can see artifacts committed after the handle opened.
Run `index_hash` again to add aliases for newly available artifacts. Temporary
aliases follow Fossil's stable artifact UUIDs, including when cleanup deletes
an artifact and SQLite reuses its integer row ID.

Readers can delay a writer's commit in rollback-journal mode. Long scans can
delay WAL checkpoints. Lock contention and recovery can return SQLite errors;
a hot rollback journal needs recovery through a writable connection. SQLite
may create or update WAL sidecar files even when the main database is opened
read-only. Keep the repository file in place while handles are open; close and
reopen them after replacing a repository file.

## Comparing storage

Run the same deterministic workloads against both implementations:

```sh
cargo run --release -p covalence-cas-sqlite --example compare -- 10000 4096
```

The arguments are blob count and bytes per blob. The example reports CSV for
related text and pseudorandom data, including put rates, checked read rates and
database size after closing. Reads follow writes with warm caches. Run repeated
trials under the same conditions before comparing speed. Compression costs
depend on the data, and this fulltext writer does not yet exploit similarity
between different blobs.
