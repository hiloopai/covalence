# Fossil storage and compatibility

`FossilCas` is a content-addressed store (CAS) using the compressed artifact
representation from [Fossil](https://fossil-scm.org/). A CAS retrieves immutable
bytes by their digest. Covalence content identifiers (CIDs) add a content format
and hash function to that digest; see the [CID specification](https://github.com/multiformats/cid).

There are two database formats:

- `FossilCas::open` creates or opens a writable Covalence database. It stores
  compressed bytes in `blob`, delta relationships in `delta`, and digest aliases
  in `covalence_hash`. Every put records BLAKE3. This is a Covalence format;
  opening it with Fossil is unsupported.
- `FossilCas::open_repository` opens an existing Fossil repository read-only.
  It reads Fossil's `blob` and `delta` tables, including chained deltas.
  SHA-1 and SHA3-256 artifact names are available directly. `index_hash` can
  compute BLAKE3 or another supported digest for the available artifacts.
  These aliases live in a temporary table and disappear when the connection
  closes. Puts return an unsupported-operation error.

The original inline SQLite store remains available as `SimpleSqliteCas` and
through the existing `SqliteCas` name. Its databases retain their format.
Neither store automatically rewrites or migrates the other store's databases.

## What matches Fossil

Fossil's stable storage schema defines `blob(rid, rcvid, size, uuid, content)`
and `delta(rid, srcid)`. The artifact's complete size is `blob.size`; a
negative size denotes a phantom whose contents have not arrived. Reading a
delta dependent on a phantom returns no bytes. Existence and size queries use
the named row's metadata without traversing or checking the delta chain.

The stored `content` starts with a four-byte, big-endian length and then a
zlib stream. The length describes the inflated payload. Without a `delta`
row, that payload is the artifact itself. With a `delta` row, it is a Fossil
delta program against the artifact identified by `srcid`. Its inflated length
can differ from the final artifact's `blob.size`.

The [delta format](https://fossil-scm.org/home/doc/trunk/www/delta_format.wiki)
uses the base-64 alphabet
`0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ_abcdefghijklmnopqrstuvwxyz~` for
integers. The header is the final size followed by a newline. Commands are:

- `count@offset,`: copy bytes from the source artifact.
- `count:bytes`: insert that many literal bytes, which may contain binary data.
- `checksum;`: finish the output.

The checksum is the wrapping sum of big-endian 32-bit words in the output,
with the last word padded with zero bytes on its right. The decoder checks
the checksum, command bounds, reconstructed size, compressed payload length,
and delta cycles. Size and chain-depth limits also apply to repository reads;
`with_limits` adjusts them for repositories with larger artifacts or deeper
chains. Reading a range reconstructs the complete artifact before slicing it.

Fossil identifies hash functions by the artifact name's length: 40 hexadecimal
characters mean raw SHA-1, and 64 mean SHA3-256. SHA3-256 is the standardized
SHA-3 function, not Keccak-256. A BLAKE3 digest is also 64 hexadecimal characters,
so placing one in Fossil's `uuid` column would misidentify it as SHA3-256.
Covalence's native format uses a separate hash-function code and digest instead.

Fossil's SHA-1 names hash the complete artifact bytes. A Git object CID hashes
the complete Git object representation, including its header. The content
codec does not add a Git header to arbitrary bytes, and raw SHA-1 aliases are
not implicitly Git blob names. SHA-1 is supported for reading legacy content;
it is not collision resistant.

## Scope of repository access

Opening a repository gives local access to its artifact bytes. Private
artifacts and artifacts present in both `blob` and `shun` are readable, as
with Fossil's content reader. This API does not apply Fossil's user permissions,
publication rules, synchronization policy, or shun cleanup. A server using it
must decide separately which artifacts its callers may read.

The reader does not create repositories, crosslink manifests, manage checkouts,
update `unclustered` or `rcvfrom`, or implement Fossil's synchronization protocol.
Fossil can choose delta bases using file and version history; native Covalence
puts initially write compressed fulltexts. Delta selection, persistent cache
indexes, eviction, and direct writes into real repositories remain separate
work. Compression and the extra indexes have workload-dependent costs; this
initial implementation makes no throughput claim against the simple backend.

## Active repositories

The reader keeps SQLite's locking and change detection enabled. Each read
transaction covers artifact lookup, delta-chain metadata and compressed
payloads. Committed representation rewrites therefore become visible between
operations. The reader can see newly committed native artifact names without
reopening. Its temporary multihash index needs another `index_hash` call to
include new artifacts or phantoms whose content has arrived.

Temporary aliases store the native artifact UUID rather than an integer RID.
Fossil can delete artifacts during shun cleanup and reuse their RIDs on later
inserts. A deleted UUID becomes unavailable through its old aliases. Reindexing
can refresh an alias when the same bytes return under a different native hash.
Aliases assume that a native UUID continues to name the same fulltext. Checked
reads verify the requested digest; unchecked reads and metadata rely on the
repository's integrity.

Read transactions can delay commits in rollback-journal mode and checkpoint
progress in WAL mode. SQLite lock contention and recovery errors propagate as
backend errors. Opening the main database read-only can still create or update
WAL sidecar files, subject to filesystem permissions. Recovery of a hot rollback
journal requires a writable connection. Keep a repository file in place while
it is open; close and reopen readers after replacing the file. An immutable
SQLite URI disables locking and change detection and is unsuitable for a
repository that Fossil may change.

## Sources and validation

The implementation review used Fossil's public source at mirror revision
[`8b9a4b24c0e1f003d548cc3767494d3a0263eaa4`](https://github.com/drhsqlite/fossil-mirror/commit/8b9a4b24c0e1f003d548cc3767494d3a0263eaa4),
corresponding to Fossil check-in
[`205060d4b2b23c668553d627661e0d3fbeed7b436cfba0286d465e849da7af39`](https://fossil-scm.org/home/info/205060d4b2b23c668553d627661e0d3fbeed7b436cfba0286d465e849da7af39):

- [`schema.c`](https://github.com/drhsqlite/fossil-mirror/blob/8b9a4b24c0e1f003d548cc3767494d3a0263eaa4/src/schema.c): stable artifact tables and phantom/private/shun definitions.
- [`blob.c`](https://github.com/drhsqlite/fossil-mirror/blob/8b9a4b24c0e1f003d548cc3767494d3a0263eaa4/src/blob.c): `blob_compress` and `blob_uncompress` framing.
- [`delta.c`](https://github.com/drhsqlite/fossil-mirror/blob/8b9a4b24c0e1f003d548cc3767494d3a0263eaa4/src/delta.c): integer encoding, delta commands, and checksum.
- [`content.c`](https://github.com/drhsqlite/fossil-mirror/blob/8b9a4b24c0e1f003d548cc3767494d3a0263eaa4/src/content.c): `content_get`, availability, insertion, and delta-base selection.
- [`hname.c`](https://github.com/drhsqlite/fossil-mirror/blob/8b9a4b24c0e1f003d548cc3767494d3a0263eaa4/src/hname.c): SHA-1/SHA3-256 identification and hash policies.

The integration test creates a repository with the real Fossil executable,
adds SHA-1 and SHA3-256 artifacts, and asks Fossil to generate chained deltas.
It compares reads with Fossil's `artifact` output, exercises phantoms and
resource limits, and checks that repository bytes are unchanged after reads
and temporary indexing. Fossil is included in the Nix development shell.
Outside that shell, set `FOSSIL` to its executable path; the CLI integration
tests skip when no executable is installed.
