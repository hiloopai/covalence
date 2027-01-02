# Covalence for Python

Content identifiers (CIDs), DASL values, and content-addressed and key-value
stores, from Python.

`covalence.config` also provides application directories and TOML configuration.

The experimental [`covalence.history` client](https://github.com/hiloopai/covalence/blob/main/crates/python/history.md) retains a pinned
source part and indexes it for checked historical reads.

```pycon
>>> from covalence import Cid, Value
>>> cid = Cid.of(b"payload", "sha256")
>>> Cid(str(cid)) == Cid(bytes(cid)) == cid
True
>>> cid.hash, cid.codec
(Hash('sha256'), Codec('raw'))
>>> value = Value({"a": cid})
>>> Value.decode(value.encode()) == value
True
>>> value.links() == [cid]
True
>>> value.cid("sha256") == Cid.of(value.encode(), "sha256", "drisl")
True

```

## AppView projections

Use `covalence.appview` to project an ordered log into rows in memory.
Each event declares all the row names it can read or change. Load the
batch's dependencies from one snapshot and supply `None` for absent rows.

```pycon
>>> from covalence.appview import Batch, ViewDefinition, ViewIndex
>>> events = {3: b"red", 8: b"blue"}
>>> batch = Batch((n, ["color"]) for n in events)
>>> batch.dependencies
('color',)
>>> batch.fold({"color": None}, lambda n, rows: {"color": events[n]})
[('color', None, b'blue')]
>>> view = ViewDefinition("colors", ("paint",), {"by_color": ViewIndex(("color",))})
>>> doc = {"color": "blue"}
>>> (index, key), = view.entries(view.project(doc))
>>> key.hex()
'03626c75650000'
>>> view.verify_entry(index, key, doc)
True

```

Keys concatenate nulls, signed 64-bit integers and escaped UTF-8 text,
in that order. Booleans use the integer encoding. Index predicates can
filter documents before expanding a list with `each`. Compare the whole
set from `entries` to detect missing postings. The checkpoint `name`
includes index fields but excludes predicates and expansion. Increment
`reducer` when such changes require a fresh checkpoint.

Use `fold_revisions` before planning a batch when events supersede older
revisions. Extract one candidate per group in each round. Missing and
already applied projections fall back to older events in that group.

```pycon
>>> from covalence.appview import Revision, fold_revisions
>>> revisions = [Revision(n, "door", "paint", "color") for n in (3, 8)]
>>> def extract(batch):
...     return [None if r.position == 8 else (r.position, events[r.position]) for r in batch]
>>> fold_revisions(revisions, {"door": 2}, lambda event: event, extract)
[b'red']

```

Keep callbacks deterministic. A failed fold returns no changes, but it cannot
undo side effects in a callback. The caller owns atomic writes and progress
tracking. Compare `view_digest` with a trusted replay to detect missing rows.

## WebAssembly

Run an import-free [core v1 module](https://github.com/hiloopai/covalence/blob/main/crates/lib/wasm/README.md)
with Wasmtime. The example reads the echo fixture from this checkout.

```pycon
>>> from pathlib import Path
>>> from covalence.wasm import Budget, Limits, WasmRuntime
>>> source = (Path(__file__).parents[1] / "lib/wasm/tests/vectors/echo.wasm").read_bytes()
>>> runtime = WasmRuntime(Limits(output_bytes=1024))
>>> echo = runtime.compile(source, expected=Cid.of(source))
>>> echo.run(b"hello", Budget(fuel=10000))
b'hello'

```

- Compilation and execution release the GIL. Share compiled modules across
  threads. Every call has fresh memory and globals.
- The default limits allow 8 MiB of code, 64 MiB of linear memory, 65,536
  table entries and 1 MiB each of input and output. Set `cache_bytes=0`
  to disable compiled module retention.
- Each call defaults to 10 million fuel. Use `cpu_ms`, `deadline_ms` or
  `budget.cancel()` from another thread to interrupt execution. Time checks
  can overshoot. Execution budgets exclude compilation.
- Catch `covalence.wasm.WasmError` and inspect its `kind`, for example
  `"ForbiddenImport"` or `"OutOfFuel"`. Treat all returned bytes as untrusted.

## Search

`covalence.search` stores immutable indexes on a `Cas`. Supply words in the
same form at indexing and query time. Only text fields need declaring.
Terms and integers filter without affecting scores. IDs and payloads are bytes.

```pycon
>>> from covalence import Cas
>>> from covalence.search import Document, Query, SegmentStore, Sort
>>> store = SegmentStore(Cas.memory())
>>> empty = store.create(["title"])
>>> note = Document(b"n", text={"title": ["green", "beans"]}, terms=[("shelf", "food")], payload=b"Green beans")
>>> root = store.append(empty, add=[note])
>>> query = Query.word("title", "beans") & Query.term("shelf", "food")
>>> snapshot = store.open(root)
>>> hit, = snapshot.search(query, order=[Sort.score()], limit=1)
>>> hit.payload
b'Green beans'
>>> snapshot.search(query, order=[Sort.score()], limit=1, after=hit.position)
[]
>>> removed = store.append(root, delete=[query])
>>> store.open(removed).search(query, order=[], limit=1)
[]

```

Keep the root with your source position. Publish both with one conditional
write. `store.compact(root)` returns a new root or `None`. For concurrent
writers, `store.merge(root)` does the slow work and `store.apply(newer, merge)`
carries newer deletes forward, returning `None` if an input disappeared.
Pass `Policy(...)` to either to change when segments merge, and
`SegmentStore(cas, engine=Engine(...))` to change compression and memory use.
Keep all blocks of retained roots. A delete does not erase earlier snapshots.
Only open roots from trusted writers. Calls block and release the GIL during
index and store operations.

## Install

Install the dev.25 wheel from GitHub Releases.

```sh
pip install --no-index --only-binary=:all: \
  --find-links https://github.com/hiloopai/covalence/releases/expanded_assets/python-v0.1.0-dev.25 \
  covalence==0.1.0.dev25
```

- Wheels cover CPython 3.11 and later on Linux (x86_64 and aarch64, glibc
  2.28 or later) and macOS (arm64).
- On other platforms, download the source distribution from the
  [release](https://github.com/hiloopai/covalence/releases/tag/python-v0.1.0-dev.25).
  Building it with pip requires Rust 1.98 or later.
- Each wheel and the sdist include `THIRD-PARTY-LICENSES.md`, the licenses of
  the Rust crates compiled into the package.

## Terms

- A **CID** ([content identifier](https://github.com/multiformats/cid)) names
  bytes by their hash. It holds a codec, which says how the bytes are
  encoded, a hash function, and the digest.
- A **multicodec** code is a number from the
  [multicodec table](https://github.com/multiformats/multicodec) that names a
  codec or a hash function.
- [**DASL**](https://dasl.ing) is a small set of specifications for CIDs and
  data. [**DRISL**](https://dasl.ing/drisl.html) is its deterministic CBOR
  encoding, which CIDs label with the `dag-cbor` codec.
  [**BDASL**](https://dasl.ing/bdasl.html) allows BLAKE3 alongside SHA-256.
- A **CAS** (content-addressed store) keeps bytes and finds them by their
  CIDs.

## Measuring a Binary Stream

Use `digest_fileobj` to read a binary stream through EOF from its current
position. It does not rewind or close the stream. Use `DigestAccumulator`
instead when the caller supplies the chunks with `update` and calls `finish`.
Both can set `max_len` and select `"sha256"`, `"blake3"` or `"both"` (the
default). A result describes the bytes read; it does not verify a claim.

```pycon
>>> from io import BytesIO
>>> from covalence import Cid, digest_fileobj
>>> result = digest_fileobj(BytesIO(b"hello"), max_len=5)
>>> result.len, result.raw_blake3 == Cid.of(b"hello", "blake3")
(5, True)
>>> result.raw_sha256 == Cid.of(b"hello", "sha256")
True
>>> result.sha256.hex()
'2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824'

```

## Configuration

`covalence.config` selects application directories and reads TOML using the
same Rust implementation as `covalence-lib-config`.

```pycon
>>> from covalence import config
>>> str(config.config_dir("example", override_dir="settings"))
'settings'
>>> config.parse('enabled = true\nworkers = 2')
{'enabled': True, 'workers': 2}

```

- `config_dir`, `cache_dir`, `data_dir`, `state_dir` and `runtime_dir` return
  `pathlib.Path`. Each takes an application name and an optional keyword
  `override_dir`. An override is returned unchanged, including relative paths.
  Without an override, names must be a single non-empty directory component;
  `.`, `..`, separators, colons and NUL raise `ValueError`.
- Unix, including macOS, uses `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`,
  `XDG_DATA_HOME`, `XDG_STATE_HOME` and `XDG_RUNTIME_DIR`, respectively. Unset,
  empty and relative variables fall back to `~/.config`, `~/.cache`,
  `~/.local/share` and `~/.local/state`. Runtime falls back to state.
- Windows uses roaming application data for config, data, state and runtime,
  and local application data for cache. An unavailable home raises `OSError`.
- Directory lookups do not create paths or enforce permissions. A runtime
  fallback does not have session lifetime or permission guarantees.
- `parse(text)` returns a dict. `read(path)` reads a UTF-8 file and returns
  `{}` if it is missing, including a missing parent. `read_required(path)`
  raises `FileNotFoundError` instead, suitable for a user-supplied config path.
  Invalid TOML raises `ValueError`; other read failures raise `OSError`.
- TOML tables, arrays and scalars become dicts, lists, str, bool, signed 64-bit
  int and float. Date/time values become `datetime.datetime`, `datetime.date`
  or `datetime.time`, retaining offsets and truncating fractions to
  microseconds. Integers outside the signed 64-bit range, and dates Python
  cannot represent, raise `ValueError`.
- Files are read in full. This API adds no file-size limit, schema validation,
  interpolation, environment expansion or layer merging; callers validate
  their configuration fields. Normal filesystem symlink semantics apply.

## CIDs, hashes and codecs

- `Cid` is any CIDv1 with a digest of at most 64 bytes. `Cid(x)` takes text
  or binary; `Cid.from_text` and `Cid.from_bytes` take only one.
- Text is `b` and lowercase base32 only. Invalid CIDs raise `ValueError`.
- `Hash` and `Codec` wrap multicodec codes. `from_code` takes an int, and
  the constructors take names:
  - hashes: the multicodec names `"sha1"`, `"sha2-256"`, `"sha2-512"`,
    `"sha3-256"` and `"blake3"`, or the `hashlib` names `"sha256"`,
    `"sha512"` and `"sha3_256"`;
  - codecs: `"raw"`, `"dag-cbor"` (or `"drisl"`) and `"git-raw"`.
- `Cid.of` hashes with `"blake3"` and `"raw"` by default.
- `Cid.of_file(path)` is the raw BLAKE3 `Cid` of a file, as `Cas.put_file`
  returns it, without storing it or reading the file into memory.
- `Cid.of_fileobj(file, max_bytes=..., expected_length=...)` hashes an
  already-open, seekable binary file object once from offset zero, without
  storing it or holding it in memory. It uses the same bounded reader as
  `Cas.put_fileobj`, and leaves the caller's source open at EOF on success.
  Keep that source unchanged and exclusively owned until it returns.

## Values

- `Value` is a DASL value. `Value(...)` takes None, bool, int, str, bytes,
  `Cid`, `Value`, lists, tuples and dicts with str keys. It checks the same
  rules as `decode`:
  - links must be DASL CIDs;
  - integers outside i64, floats and nesting deeper than 126 raise
    `ValueError`.

  Other types raise `TypeError`.
- `Value.to_json` and `Value.from_json` use the ATProto JSON form of
  `covalence-lib-dasl`.
- `Value.cid()` is the DRISL BLAKE3 CID of the value's encoding.
  Pass `"sha256"` or `Hash("sha256")` to hash the same bytes with SHA-256.
  This leaves the links inside the value unchanged.

## Key-value stores

- `Kv` is a byte key-value store:
  - `Kv.memory()` makes one in memory;
  - `Kv.s3("s3://bucket/prefix/")` (or `Kv.s3("bucket", "prefix")`) makes
    one in S3.
- S3 is configured as the AWS SDKs are:
  - the region is `region=`, else from `AWS_REGION`, the profile or EC2
    instance metadata, which can take a moment off EC2;
  - the endpoint is from `AWS_ENDPOINT_URL` or the profile's `endpoint_url`,
    else AWS's for the region, so other S3 services need `AWS_ENDPOINT_URL`;
  - credentials come from the SDKs' default chain: environment variables,
    profile files, web identity, ECS or EKS Pod Identity, or EC2 instance
    roles. They are fetched at the first request; missing or failed
    credentials raise `StoreError` then.
  - `profile=` picks the profile instead of `AWS_PROFILE` or `default`; its
    credentials win over environment variables.
- `get` returns `bytes` or `None`.
- `put` replaces any value under the key.
- `exists` says whether there is a value without reading it (a HEAD on S3).
- `Kv.s3` raises `ValueError` for an invalid location, a URL with a prefix
  argument too, or no region.
- Without `s3:ListBucket`, S3 answers 403 for a missing key, so reading one
  raises `DeniedError` here and through `Cas.kv`. A bare HEAD 404 counts as
  a miss for `exists`, `Cas.has` and `Cas.missing`. It cannot distinguish a
  missing key from a missing bucket. GET reports absence only for a 404
  identifying `NoSuchKey`.
- S3 keys must be UTF-8 with non-empty `/`-separated segments other than `.`
  and `..`; other keys raise `StoreError`.
- On S3, values over 8 MiB go up as multipart uploads, and values come down
  in ranged GETs of 8 MiB, 16 parts or ranges at a time. Upload parts grow
  when needed to stay within 10,000 parts. Covalence checks
  [S3's limits](https://docs.aws.amazon.com/AmazonS3/latest/userguide/qfacts.html)
  before upload: at most 10,000 parts of 5 GiB each, subject to the platform's
  allocation limit.
- `Kv.s3(..., upload_buffer_bytes=n)` caps aggregate upload payload
  reservations across calls sharing that store. An upload reserves the smaller
  of its length and its part size times its worker count before allocating
  parts, reading its upload source or making requests. Insufficient capacity
  raises `StoreError` immediately; zero admits only empty uploads. The default
  is no budget. Reservations last through retries and cleanup.
- This budget excludes caller-owned sources, read buffers, allocator overhead,
  HTTP/TLS buffers and request metadata; it is not an RSS limit. Owned byte
  values still reserve their planned payload even though their parts share the
  original allocation. File helpers may hash their source before upload
  admission. A larger legal object can need a larger budget because its parts
  grow; rejection does not consume its upload source or create an upload.

## Content-addressed stores

```pycon
>>> from covalence import Cas, Kv
>>> cas = Cas.memory()
>>> cid = cas.put(b"hello")
>>> cas.size(cid)
5
>>> cas.get_range(cid, 1, 3), cas.get_range(cid, 4, 10)
(b'ell', b'o')
>>> compressed = Cas.kv(Kv.memory(), compression="zstd")
>>> compressed.put(b"hello") == cid
True
>>> compressed.get(cid)
b'hello'
>>> browser_compatible = Cas.kv(Kv.memory(), compression="deflate")
>>> browser_compatible.put(b"hello") == cid
True
>>> brotli = Cas.kv(Kv.memory(), compression="br")
>>> brotli.put(b"hello") == cid
True

```

- `Cas` is a CAS. Make one with:
  - `Cas.memory()`;
  - `Cas.sqlite_simple(path)`, in memory without a path, for uncompressed
    blobs in the original SQLite format; `Cas.sqlite(path)` is its alias;
  - `Cas.fossil(path)`, in memory without a path, for compressed blobs using
    Fossil's encoding in a Covalence database;
  - `Cas.fossil_repository(path)`, for reading an existing Fossil repository
    without changing it;
  - `Cas.http(url, bearer=token)` for a bearer-authenticated block endpoint
    (see [Composing clients](#composing-clients)).
  - `Cas.kv(kv, prefix)`, keeping blocks in a `Kv` under
    `prefix/blake3/<digest>/bytes`.
- `Cas.kv(kv, compression="zstd", level=3)` keeps Zstandard frames under
  `bytes.zst`, with CIDs of the uncompressed bytes. Raw and compressed
  stores use separate keys. Existing Zstandard frames, including frames
  without a content size and concatenated frames, can be read.
- `compression="identity"` (the default) and `compression=None` store the
  unchanged bytes. Codec names follow HTTP content encodings.
- `Cas.kv(kv, compression="deflate", level=3)` stores RFC 1950 zlib-wrapped
  DEFLATE under `bytes.deflate`, with the same logical CIDs. These streams work
  with Python's `zlib` and the browser's `CompressionStream("deflate")` and
  `DecompressionStream("deflate")`; this is not raw DEFLATE.
- `Cas.kv(kv, compression="gzip", level=3)` stores RFC 1952 gzip under
  `bytes.gz`, compatible with Python's `gzip` and the browser's
  `CompressionStream("gzip")` and `DecompressionStream("gzip")`.
- `Cas.kv(kv, compression="br", level=3)` stores RFC 7932 Brotli under
  `bytes.br`, with the same logical CIDs. The HTTP content encoding is `br`;
  the Compression Streams API calls it `"brotli"`, where supported. Levels
  clamp to 0 through 11, with zero selecting the fastest compression. Reads
  require one complete stream and reject trailing data.
- Deflate and gzip levels clamp to 0 through 9, where zero keeps the wrapper
  but disables compression. Zstandard's zero instead selects its default level.
  Each codec uses separate keys, with no automatic migration. Deflate and gzip
  reads reject truncated streams, invalid checksums and trailing data.
  Gzip follows the browser profile: exactly one member, with concatenated
  members rejected.
- Python wheels include all codecs. Custom Rust builds can disable codec
  families; using a disabled codec raises `UnsupportedError`.
- Codec names select storage formats. HTTP headers and negotiation belong to
  the serving application. Before serving stored Zstandard frames directly,
  apply the [RFC 9659](https://www.rfc-editor.org/rfc/rfc9659.html) requirements:
  storage frames may require a decoder window larger than HTTP's 8 MiB limit.
- Compressed streaming writes finish and check a frame on temporary disk
  before storage; reads decode as the backend supplies bytes. Sizes and
  ranges scan the complete frame, retaining only a count or the requested
  bytes. These operations still depend on the backend's transfer buffering.
  Rust async reads fetch the encoded value whole before decoding; they do not
  collect the expanded block for a size or range.
- `put` returns the raw BLAKE3 `Cid`, after checking that the store kept the
  data under it. `Cas.sqlite`, `Cas.sqlite_simple`, and `Cas.fossil` accept
  `read_only=True` with an existing database path, preserving its settings and
  rejecting writes. `Cas.fossil_repository` is read-only: writes raise
  `UnsupportedError`, and raw SHA-1 and SHA3-256 CIDs address artifacts by
  their Fossil hashes. `Cas.fossil` databases are not complete Fossil
  repositories.
- Fossil stores limit decoded fulltexts and delta programs to 64 MiB and
  delta chains to 128 links; exceeding these limits raises `StoreError`.
  Ranges reconstruct the complete artifact before slicing it.
- `Cas.kv` never replaces a block its `Kv` already holds: on `Kv.s3` each
  write is conditional (`If-None-Match: *`), so concurrent writers of one
  block race safely and the first one's bytes stay.
- `put_value(value)` stores the DRISL encoding of a `Value` (or what
  `Value(...)` takes) and returns its DRISL CID, which is `value.cid()`.
  It accepts SHA-256 links by default. Pass `profile="bdasl"` to allow BLAKE3
  links in the value.
- `get` returns the bytes and `get_fact` a `BlobFact`, both checked against
  the CID; a failed check raises `IntegrityError`.
- `has` and `missing(cids)` say which CIDs the store holds bytes for,
  without checking their integrity:
  - SQLite stores check their indexes, without reading the bytes;
  - `Cas.kv` asks its `Kv` whether the key exists (a HEAD on S3);
  - `Cas.memory` looks the bytes up in memory.
- `info` and `stats` return native values.
- `size(cid)` and `get_range(cid, start, length)` return a byte count, or up
  to `length` bytes from `start`, as the store vouches for them.
  `size_unchecked` and `get_range_unchecked` require no checks. `Cas.http`
  verifies the full block before slicing a range.
  - Missing values return `None`, even for a zero `length`.
  - Ranges are clipped at the end.
  - Stores without native ranges fetch the whole value and slice it.

### Composing clients

`covalence.cas.CasClient` is a synchronous protocol with two methods,
`put(bytes) -> Cid` and `get(Cid) -> bytes | None`. Pass a `Cas` directly.
For other implementations, `VerifiedCas(client)` checks the raw BLAKE3 CID
returned by each write and verifies each read against its requested CID.
Both client wrappers use the native store limit of 32 digest bytes per key.

```pycon
>>> from covalence.cas import CachedCas
>>> cache, upstream = Cas.memory(), Cas.sqlite()
>>> client = CachedCas(cache, upstream)
>>> key = upstream.put(b"block")
>>> client.get(key), cache.get(key)
(b'block', b'block')
>>> upstream.get(client.put(b"next"))
b'next'

```

`CachedCas` also accepts a `covalence.cache.Cache[Cid, bytes]` in place of
the first store. It checks the upstream write receipt before filling the
cache. With `MemoryLruCache`, it reuses verified blocks and their immutable
Python bytes on hits. Values written directly to the mapping, custom cache
responses and SQLite reads still require verification. Only a miss falls through.
Cache errors propagate even if the upstream write succeeded.

Keep a separate cache for each upstream authority. Hits bypass upstream
access and availability checks. If a caller needs fresh evidence that a
block is still available, read the upstream directly.

With a key-value cache, `CachedCas` charges payload bytes (at least one),
excluding object overhead. Raw and DRISL requests for the same BLAKE3 or
SHA-256 digest share the raw CID key. Other codecs keep separate keys.
For a persistent BLAKE3 block cache, pass `Cas.sqlite(path)` directly.

`Cas.http(url, bearer=token, max_bytes=32 << 20)` takes the base URL of a
block endpoint. Use HTTPS, except for loopback tests on `127.0.0.1`.
It appends the raw BLAKE3 CID for both raw and DRISL blocks, uses HEAD for
metadata, and verifies each GET. Each PUT requires a 201 response followed
by a verified GET. The limit applies to both uploads and downloads.
Redirects are disabled. A missing read returns `None`. Access failures
(401 or 403) raise `DeniedError`, and throttling or outages raise
`UnavailableError`.

### Checking individual batch results

Use `read_many` with a source client, or `verify_blocks` with bytes you
already fetched. Supply the expected CIDs from a trusted source. Both
functions preserve request order and count repeated and corrupt bytes
toward `max_bytes`. Exceeding the limit raises `OverflowError`.

- `read_many` fetches each distinct CID once in first-occurrence order.
  `verify_blocks` checks each response separately, even for repeated CIDs.
- Each check uses the requested hash algorithm. For a raw block provider,
  call `cid.to_raw()` before requesting a block. This preserves the hash.

```pycon
>>> from covalence.cas import read_many, verify_blocks
>>> read_many(upstream, [key], max_bytes=5)[0].data
b'block'
>>> results = verify_blocks([key] * 3, [b"block", None, b"wrong"], max_bytes=10)
>>> [(r.status, r.data) for r in results]
[('verified', b'block'), ('missing', None), ('corrupt', None)]

```

A provider that raises an error aborts the batch. This includes a
`VerifiedCas` that has already detected corruption. Keep using
`VerifiedCas.get_many` when the whole batch must pass together.

### Reading from async code

Every store call blocks its thread and releases the GIL. `AsyncCas(client)`
runs the calls of any client on threads of its own, so an event loop can await
them:

```pycon
>>> import asyncio
>>> from covalence.cas import AsyncCas
>>> blocks = AsyncCas(client, max_concurrency=8)
>>> async def read():
...     async with asyncio.timeout(10):
...         return await asyncio.gather(blocks.get(key), blocks.get(Cid.of(b"other")))
>>> asyncio.run(read())
[b'block', None]

```

- `get`, `get_many` and `get_typed` verify every block, like their blocking
  twins, and raise the same errors.
- `await blocks.read_many(cids, max_bytes=limit)` returns individual results.
- `async for cid, data in blocks.read_chunks(groups, prefetch=16)` reads
  one payload per sequence of CIDs. Batches can span payloads. A singleton
  keeps its raw CID. Empty and multi-block payloads use the raw BLAKE3 CID
  of the joined bytes. Limit payload sizes at the source.
- Use `async for chunk in blocks.read_chunks(file, window=4)` to read a
  `ChunkedFile`. Consume the entire stream before accepting the file.
- `await blocks.run(operation, ...)` runs any other blocking call, such as
  `client.put` or `verify_closure`.
- At most `max_concurrency` calls run at once. Calls that a caller gave up on
  count until they finish, so timeouts cannot pile up threads.
- One `get_many` takes one place and reads up to 16 blocks from S3 at the same
  time, or as many as `Kv.s3(..., concurrency=n)` says. For many small blocks it
  is also the faster choice with local stores.
- A read holds its block twice for a moment, and copying it into Python stops
  the event loop. With blocks of several MiB, keep `max_concurrency` near 8.

### Bounded caches

Implement just `get(key, default=None)` and
`set(key, value, *, cost=None, ttl=None)` to satisfy the synchronous
`covalence.cache.Cache[K, V]` protocol. Both `CachedCas` and the
`@cached` decorator accept custom backends.

```pycon
>>> from covalence.cache import MemoryLruCache, cached
>>> results = MemoryLruCache[str, bytes](1024, ttl=60)
>>> @cached(results, key=str.casefold)
... def encode_label(text: str) -> bytes:
...     return text.casefold().encode()
>>> encode_label("Blue") == encode_label("BLUE")
True
>>> results.stats().hits, results.stats().weight
(1, 4)
>>> results.get_or_set("red", lambda: b"red")
b'red'
>>> del results["blue"]
>>> "blue" in results
False

```

- `MemoryLruCache(budget, *, ttl=None)` is a thread-safe Rust cache.
  By default, bytes, bytearrays and memoryviews cost their byte length
  at insertion. Other objects cost one unit. Override with a nonnegative
  integer `cost`. Each entry costs at least one unit. An oversized write
  leaves its key absent without displacing other keys.
- Reads refresh recency. A fixed lifetime in seconds runs from insertion.
  Set `ttl` per write to override the default. Zero expires immediately.
  `NoopCache()` always misses.
- Both caches support `in`, `len`, indexing, assignment, deletion,
  `get_or_set(key, loader, *, cost=None, ttl=None)`, `pop(key, default=None)`,
  `delete(key)` and `clear()`. Membership checks leave recency unchanged.
  `stats()` returns a frozen `CacheStats` with cumulative `hits`, `misses`
  and capacity `evictions`, plus live `entries`, `weight` and `budget`.
- `@cached(cache, *, key=None, cost=None, ttl=None)` preserves the function
  signature. The default key includes the function, positional arguments
  and sorted keyword pairs. Arguments must be hashable. A custom key
  receives the original call arguments and controls sharing across functions.
  `cost` can be an integer or a function of the result.
- Loaders and decorated functions run outside the lock. Concurrent misses
  can compute more than once. Exceptions propagate without caching a result.

### Typed DRISL records

`put_typed` and `get_typed` accept models following the `DrislModel` protocol.
They use Pydantic v2's `model_dump(mode="python")` and
`model_validate(fields, strict=True)` conventions. Covalence does not import
Pydantic. With Pydantic installed, a model can accept a CID or canonical
text using `link` and retain the native link in DRISL.

```python
from typing import Annotated

from covalence import Cas, Cid
from covalence.cas import get_typed, link, put_typed
from pydantic import BaseModel, BeforeValidator, ConfigDict

class Entry(BaseModel):
    model_config = ConfigDict(arbitrary_types_allowed=True, extra="forbid")
    parent: Annotated[Cid, BeforeValidator(link)]
    body: bytes

store = Cas.memory()
entry = Entry(parent=store.put(b"parent"), body=b"message")
cid = put_typed(store, entry)
assert get_typed(store, cid, Entry) == entry

class RevisedEntry(Entry):
    note: str | None = None

assert get_typed(store, cid, RevisedEntry).note is None
```

- `link` accepts a raw or DRISL CID or its canonical text. The default
  `profile="bdasl"` accepts SHA-256 and BLAKE3. `profile="strict"` accepts
  only SHA-256. Both require a 32-byte digest.
- `put_typed` and `get_typed` accept the same profiles, with the same
  default. The profile applies to links encoded inside the record.
- `put_typed` requires the validated model to encode to exactly the same
  bytes before writing. With either profile it verifies the raw BLAKE3
  receipt from `client.put` and returns the DRISL BLAKE3 CID.
- `get_typed` takes a DRISL BLAKE3 or SHA-256 CID. It requests the
  corresponding raw CID, verifies the bytes and checks canonical DRISL.
  A SHA-256 read needs a client that can look up that raw SHA-256 key.
  To require SHA-256 for both the record and its links, use
  `get_typed(store, link(cid, profile="strict"), Entry, profile="strict")`.
- Reads return `None` on a miss. Otherwise the schema can supply defaults,
  transform fields or ignore unknown fields. Use `extra="forbid"` to
  reject unknown fields in Pydantic.
- When a database or message already carries the record bytes, use
  `decode_typed(cid, data, schema, profile="bdasl")` with the expected CID.
  It applies the same digest, codec, profile and schema checks without
  reading or filling a store.
- Invalid records on write and schema validation failures on read raise
  `SchemaError`. Wrong receipts, invalid record CIDs and blocks that fail
  digest or DRISL checks raise `IntegrityError`.

### Chunked files

`ChunkedFile.store` accepts a binary stream with a known length and
SHA-256 digest. It stores separately addressed raw BLAKE3 blocks,
combining short reads so the layout depends only on the bytes and
`block_size`. Publish the returned manifest with `put_typed`.

```pycon
>>> from hashlib import sha256
>>> from io import BytesIO
>>> from covalence import Cas, Cid
>>> from covalence.cache import MemoryLruCache
>>> from covalence.cas import CachedCas, get_typed, put_typed, walk_blocks
>>> from covalence.files import ChunkedFile
>>> origin = Cas.memory()
>>> client = CachedCas(MemoryLruCache[Cid, bytes](32 << 20), origin)
>>> data = b"abcabc!"
>>> file = ChunkedFile.store(client, BytesIO(data), size=len(data),
...                          sha256=sha256(data).digest(), block_size=3)
>>> root = put_typed(client, file.with_block_size(3))
>>> manifest = get_typed(client, root, ChunkedFile)
>>> manifest.block_size
3
>>> manifest.read_range(client, 2, 7)
b'cabc!'
>>> list(manifest.iter_bytes(client))
[b'abc', b'abc', b'!']
>>> graph = dict(walk_blocks(client, [root], max_blocks=3, max_bytes=1024))
>>> set(graph) == {root, Cid.of(b"abc"), Cid.of(b"!")}
True

```

- The default DRISL map has exactly four fields. `type` is
  `"covalence.chunked-file.v1"`, `size` is the total byte count,
  `sha256` is the 32-byte digest and `blocks` is a list of native links
  in file order. To read an existing list without changing its enclosing
  record, construct `ChunkedFile(size, bytes.fromhex(checksum), tuple(links))`.
- `file.with_block_size(n)` returns a `covalence.chunked-file.v2` manifest
  with an integer `block_size` field. Use the size passed to `store`.
  The block links stay the same but the manifest CID changes. Publish v2
  only after all readers support it.
- `file.read_range(client, start, end)` and `await async_cas.read_range(file,
  start, end)` read up to but not including `end`. Trust the manifest for
  the layout. Reads check the CID and length of each block they fetch, not
  the whole-file SHA-256. V2 fetches only intersecting blocks. V1 has
  `block_size` set to `None` in Python and scans from the start of the file
  through the requested end.
- Each block holds between one byte and 4 MiB.
  The default block size is 4 MiB. A manifest has at most 65,536 links,
  counting repeats. An empty file has none.
- For S3, pass `window=16` to `store` and `iter_bytes`. Each then moves up to
  that many blocks at the same time, and holds them in memory.
- Storage reads from the current position and probes for EOF with one extra
  byte. A length, digest or receipt mismatch raises `IntegrityError`.
  A failed write may leave blocks behind.
- Streaming checks every block before yielding it. Complete the read to
  verify the total length and SHA-256. A missing block raises `StoreError`.
  Keep output private until completion if a partial file is unusable.

One `CachedCas` can serve both the manifest and its blocks. It keeps
encoded records, so each `get_typed` applies the requested schema.
To avoid evicting frequently used blocks during a large download, pass
`origin` to `manifest.iter_bytes` for that file.

This manifest names a list of stored blocks. `ChunkManifest` checks
ranges of one stored blob. Directory snapshots and `Vfs` have their own
file representations.

### Walking linked blocks

`walk_blocks(client, roots, max_blocks=..., max_bytes=...)` yields
`(cid, bytes)` pairs in breadth-first order. It verifies every block,
follows native links in DRISL and treats raw blocks as leaves. It visits
each distinct CID once, including its codec in the comparison. Traversal
checks the graph's blocks and links. Use `iter_bytes` to check a file's
order, length and digest.

The count limit includes discovered links waiting to be read. The byte
limit applies to the total size of visited blocks. Both this iterator
and `ChunkedFile.iter_bytes` call `CasClient.get`, which may fetch a whole
oversized block before the length check. Set a transport limit if needed.
Use a client authorized for the entire graph.

### Exchanging missing blocks

Keep one `BlockTransfer` per endpoint across batches. Choose the roots
independently and use clients permitted to read each full CID. Filter
the offer before probing a shared store.

```pycon
>>> from covalence import Cas
>>> from covalence.cas import BlockTransfer, read_path, verify_closure
>>> src, dst = Cas.memory(), Cas.memory()
>>> leaf = src.put(b"hello")
>>> root = src.put_value([leaf], profile="bdasl")
>>> dst.put(b"hello") == leaf
True
>>> graph = dict(max_blocks=16, max_bytes=4096, max_block_bytes=512)
>>> bounds = dict(graph, max_offer=2, max_batch_bytes=1024)
>>> tx, rx = BlockTransfer(**bounds), BlockTransfer(**bounds)
>>> offer = verify_closure(src, [root], max_depth=1, **graph)
>>> wanted = rx.missing(dst, offer)
>>> wanted == [root]
True
>>> payload = tx.send(src, offer, wanted)
>>> tx.acknowledge(rx.receive(dst, wanted, payload))
>>> verify_closure(dst, [root], max_depth=1, **graph) == offer
True
>>> read_path(dst, root, [root, leaf], **graph)
b'hello'

```

For larger graphs, split the inventory into offers within the count and
payload limits. A bounded dictionary of blocks from `walk_blocks` can
also serve as the source for `send`. Pass the local request to `receive`.
The whole batch must match before any write. Providers may implement
`missing` and `put_many` with ordered lists of CIDs as replies. The
fallback uses `get` and `put`. Reads use full CIDs and write receipts
must match the raw CIDs. A BLAKE3-only writer cannot accept SHA-256 blocks.

Verify the destination closure before publishing a root. This checks even
pre-existing blocks and bounds the length of every path in edges. A batch
receipt alone cannot establish completeness or retention. A failed store
write can leave partial data. Limit encoded messages and incoming reads
at the transport. A provider with only `get` can fetch an oversized block
before the byte check.

### Prolly maps

`ProllyMap` indexes byte keys by the same rules as `Cas.put_map`. The same
entries give the same root CID regardless of edit order. Each successful
`put`, `delete` or `apply` advances the handle and returns its root. Batch
edits must have strictly increasing keys. Use `None` to delete a key and
`Value(None)` to store null.

```pycon
>>> from covalence import Cas, ProllyMap, Value
>>> from covalence.cas import walk_blocks
>>> store = Cas.memory()
>>> event = store.put_value({"sequence": 1})
>>> index = ProllyMap(store)
>>> before = index.root
>>> root = index.put(b"events/1", Value(event))
>>> list(index.diff(before, root)) == [(b"events/1", None, Value(event))]
True
>>> fresh = Cas.memory()
>>> for cid, data in walk_blocks(store, [root], max_blocks=10, max_bytes=4096):
...     assert fresh.put(data) == cid.to_raw()
>>> replay = ProllyMap(fresh, root)
>>> replay.verify()
>>> next(replay.prefix(b"events/"))[1].to_native() == event
True

```

Opening a root is lazy. Reads and edits check the nodes they load.
`verify()` rereads every map node and checks its hash and position in
the canonical tree. To check linked event payloads as well, exhaust
`walk_blocks`. The example copies BLAKE3 blocks unchanged and keeps
the original event link, including its codec.

### Ordered events and subject heads

`covalence.events.EventIndex` binds the Rust Prolly implementation of the
`EventIndex` trait. It pins a map on a native `Cas`. Each
page of `(position, cid)` pairs produces a new root. Positions must
increase strictly across and within pages, but may have gaps. The
original handle stays pinned. A callback receives the position, CID and
verified DRISL value and returns a subject and a result for replay.

```pycon
>>> from covalence import Cas, ProllyMap
>>> from covalence.events import EventIndex
>>> store = Cas.memory()
>>> def project(position, cid, value):
...     event = value.to_native()
...     return event["sensor"], (position, event["reading"])
>>> a = store.put_value({"sensor": "east", "reading": 21})
>>> b = store.put_value({"sensor": "east", "reading": 22})
>>> empty = EventIndex(store, metadata={"log": "temperatures"})
>>> first = EventIndex(store, empty.append([(1, a)], project))
>>> first.check_anchor((1, a))
>>> root = first.append([(5, b)], project)
>>> ProllyMap(store, root).verify()
>>> head = EventIndex(store, root, metadata={"log": "temperatures"})
>>> list(head.range(1, 2)) == [(1, a)]
True
>>> list(head.prefix("ea")) == [("east", b)]
True
>>> head.replay(project)
[(1, 21), (5, 22)]

```

The wire layout uses three kinds of keys.

- The empty key holds a DASL map with `position` alongside the caller's
  metadata. For consecutive positions starting at one, `position` is the
  last position (zero when empty), which is also the count. With gaps,
  `position` is `[last_position, count]` with `0 < count < last_position`.
  The Python `head.position` property always returns an integer.
- `event_key(position)` is `b"e/"` followed by eight big-endian bytes.
  Positions run from one to `2**63 - 1` to fit the cursor’s DASL integer.
  Each value is a DRISL BLAKE3 event link.
- `subject_key(subject)` is `b"s/"` followed by the exact UTF-8 subject.
  Its value is the last event link for that subject.

Reads are lazy. `head.diff(previous_root)` yields native
`(key, old, new)` changes and requires matching metadata. To extend a
trusted index from a journal, compare its last row with `check_anchor`
and supply only new events. Append checks the page before applying one
sorted batch. Use `ProllyMap(store, root).verify()` after the last page
to check reused map nodes before publishing the CID.

For cold replay, copy reachable blocks as in the preceding example.
`replay` verifies the map, reads each event, rejects duplicate CIDs and
checks the count, last position and every subject head against the history.
It returns a list only after all checks pass. The count detects dropped
index entries, not rows the journal never supplied to `append`. The
callback decides how to validate the schema, compare journal records and
check application identities or required payloads. Use `VerifiedCas.get`
to check a payload by CID.

### Naming the current root

A CID never changes, so something else has to say which root is current.
`covalence.refs` keeps names for roots. A write says what it expects to find,
and changes nothing if it finds something else:

```pycon
>>> from covalence import Cas
>>> from covalence.refs import MemoryRefs, RefConflictError
>>> blocks, refs = Cas.memory(), MemoryRefs()
>>> first = refs.create("notes/main", blocks.put_value({"text": "one"}))
>>> second = refs.compare_and_swap(
...     "notes/main", first.version, blocks.put_value({"text": "two"}))
>>> blocks.get_fact(refs.get("notes/main").root).value()
Value({'text': 'two'})
>>> try:
...     refs.compare_and_swap("notes/main", first.version, first.root)
... except RefConflictError as lost:
...     lost.current == second
True
>>> [name for name, head in refs.list("notes/")]
['notes/main']
>>> refs.delete("notes/main", second.version)
>>> refs.get("notes/main") is None
True

```

- `SqliteRefs(path)` keeps refs in a file for any number of processes. It can be
  the file of a `Cas.sqlite`. `S3Refs("s3://bucket/refs/")` keeps them in S3.
- Share one store among threads. The writes that arrive during a SQLite commit
  then share the next one, and reads do not wait for them.
- In S3 one name moves at most once in two round trips, however many writers it
  has. If there are many, wait a random time after a `RefConflictError`.
- **A version is never used twice for a name**, even if the name is deleted and
  created again. A version is a `str`, so it can travel in a request.
- After `StoreError` a write may have been applied. Read the name again before
  you decide what to do.
- Store and flush every block of a root before you publish it. A ref does not
  check that its root is stored.
- Any object with the methods of `Refs` is a store of refs.

The [contract](https://github.com/hiloopai/covalence/blob/main/crates/cas/refs/README.md#contract)
is the same in Rust.

### Building an image once

`covalence.oci` turns a Dockerfile and a directory into an image in a registry.
It stores every input as a recipe, whose CID is the key of the build. `Builds`
remembers the image under a name in `covalence.refs`. Unix only.

```python
from covalence.oci import BuildKit, Builds, pin_image, store_recipe

base = pin_image("alpine:3.22")  # docker.io/library/alpine@sha256:...
recipe = store_recipe(
    blocks,
    f"FROM {base}\nCOPY . /app\n",
    "path/to/app",
    buildkit_version="v0.35.2",
    frontend="sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183",
    platform="linux/amd64",
    bases=[base],
)
builder = BuildKit("docker-container://buildkitd", "ghcr.io/acme/app", timeout=3600)
build = Builds(blocks, refs, "images/").ensure(recipe, builder)
build.image  # ghcr.io/acme/app@sha256:..., for SandboxSpec
```

- Two checkouts of the same files give one recipe. Leave `.git` out of the
  context with a `.dockerignore`, since it differs between clones.
- **There is no state for a running or failed build**, so nothing has to be
  cleaned up. If two callers race, the first to finish decides, and both get its
  build.
- To build again, change an input, for example a build argument with the date.
- `BuildKit` runs the `buildctl` command. The daemon must have the BuildKit
  version in the recipe, and a secret for each of its `secret_ids`. Otherwise it
  raises `UnsupportedRecipeError`.
- `BuildFailedError` has the end of the `log`. After `BuilderUnavailableError`,
  repeat the call.

Any object with a `build` method is a builder. This one does not need a daemon:

```pycon
>>> import tempfile
>>> from covalence import Cas
>>> from covalence.oci import Build, Builds, store_recipe
>>> from covalence.refs import MemoryRefs
>>> class Fixed:
...     def build(self, store, recipe, /):
...         return Build(recipe, "registry.example/app@sha256:" + "0" * 64, size=1)
>>> blocks = Cas.memory()
>>> with tempfile.TemporaryDirectory() as directory:
...     recipe = store_recipe(
...         blocks,
...         "FROM scratch\n",
...         directory,
...         buildkit_version="v0.35.2",
...         frontend="sha256:" + "0" * 64,
...         platform="linux/amd64",
...     )
>>> builds = Builds(blocks, MemoryRefs(), "images/")
>>> builds.find(recipe) is None
True
>>> builds.ensure(recipe, Fixed()) == builds.find(recipe)
True

```

The [design](https://github.com/hiloopai/covalence/blob/main/docs/spec/oci-build.md)
says how images, stores, builders and sandboxes fit together.

### Keeping records

`covalence.repo` keeps small typed documents by collection and key, with the
names and write rules of the [AT Protocol](https://atproto.com/specs/atp). A
`Repo` is one author's records in one space. Each call to `apply` makes one
commit, and moves one ref to it:

```pycon
>>> from covalence import Cas
>>> from covalence.refs import MemoryRefs
>>> from covalence.repo import Repo, RepoConflictError, Write
>>> cas = Cas.memory()
>>> repo = Repo(cas, MemoryRefs(), "group/amy", repo="did:plc:amy",
...     space="at:space/did:plc:org/com.example.group/default")
>>> note = "com.example.note"
>>> draft, _ = repo.apply([Write.create(note, "1", {"$type": note, "text": "draft"})])
>>> cid = draft.get(note, "1")
>>> final, _ = repo.apply([Write.put(note, "1", {"$type": note, "text": "final"}, swap=cid)])
>>> try:
...     repo.apply([Write.delete(note, "1", swap=cid)])
... except RepoConflictError as lost:
...     lost.current == final.get(note, "1")
True
>>> [(op.rkey, op.prev == cid) for op in final.ops_since(draft)]
[('1', True)]
>>> _, ops = repo.apply([Write.delete(note, "1")])
>>> cas.erase([op.prev for op in ops])
>>> draft.read(note, "1").to_native()["text"]
'draft'

```

- A record is a dict whose `$type` is its collection. Nothing else about it is
  checked: validate it against its
  [Lexicon](https://atproto.com/specs/lexicon) first. `check_format` checks
  the Lexicon string formats.
- Deleting a record leaves its block in the store. `Cas.erase` removes the
  block, here the one with the text "final". Equal records share a block, so
  first check that no other record has the same `Cid`.
- `LtHash` represents the set of record paths and links. Comparing its digest
  checks the resulting set. Different sequences can reach the same set.
- Many writers of one repository take turns. Put their writes in one `apply`,
  or give each writer a repository of its own.
- A commit is not signed, and its CIDs use BLAKE3. It is not a wire format of
  the AT Protocol, whose networks use SHA-256.

You can keep your own transaction and commit format. Provide the previous
and new CIDs for each change, omitting the previous CID on creation and the
new CID on deletion. Check the previous link in your transaction.
`apply` and `apply_to` trust it and leave the input hash unchanged.

```pycon
>>> from covalence.repo import LtHash, RepoOp, record_element
>>> state = LtHash().add(record_element(note, "1", cid))
>>> edit = RepoOp(note, "1", prev=cid, cid=final.get(note, "1"))
>>> edit.apply_to(state) == state.apply([edit]) == final.state
True
>>> LtHash.from_records(final.list(), expected_digest=final.state.digest) == final.state
True

```

`LtHash.from_records` checks a listing of links. A `None` link marks a
deleted record and contributes nothing to the digest. Each path can appear
only once. For a Covalence commit, `Snapshot.verify()` also checks the
record map. Neither reads record bodies.

The [crate's page](https://github.com/hiloopai/covalence/blob/main/crates/cas/repo/README.md)
describes the model.

### Launching a sandbox

`covalence.sandbox` runs a command in a sandbox. The caller says what it needs
and never branches on which provider it has. `Providers` holds the ones an
operator installed, best first:

```pycon
>>> from covalence import Value
>>> from covalence.sandbox import Gateway, Gpu, Policy, Providers, SandboxSpec, sandbox_name
>>> enforced = {"gpu", "internet", "lifetime_seconds", "secret_env"}
>>> hosted = Gateway("https://sandboxes.example", "token", options=enforced)
>>> providers = Providers({"hosted": hosted})
>>> spec = SandboxSpec(
...     "registry.example/agent@sha256:" + "0" * 64,
...     ["agent", "--serve"],
...     policy=Policy(cpu_millis=2000, memory_mib=4096, internet=True, gpu=Gpu("H100")),
...     lifetime_seconds=3600,
...     env={"LOG_LEVEL": "info"},
...     secret_env={"AGENT_TOKEN": "secret"},
... )
>>> sorted(spec.options)
['gpu', 'internet', 'lifetime_seconds', 'secret_env']
>>> list(providers.supporting(spec))
['hosted']
>>> name = sandbox_name("run", Value("the first run").cid())

```

- `Docker(...)` runs containers on this host (Unix only). `Gateway(url, token)`
  uses an
  [HTTP sandbox gateway](https://github.com/hiloopai/covalence/blob/main/crates/app/sandbox/README.md#http-gateway),
  which can stand in front of any hosted service.
- `provider.launch(name, spec)` and `provider.status(name)` return a `Status`
  with the `health` and the `endpoints` of exposed ports.
  `provider.stop(name)` removes the sandbox.
- `provider.suspend(name)` and `provider.resume(name)` put a sandbox to sleep and
  wake it. `capabilities().suspend` says what survives: `"files"`, `"memory"`,
  or `None` if the provider cannot.
- Put secrets in `secret_env`, never in `env`. A provider may keep `env` in
  templates and snapshots that sandboxes share, and must then refuse
  `secret_env`. With such a provider, set `identity_url` to a service that hands
  out the secrets. The provider signs the sandbox's requests to it.
- Set `lifetime_seconds=None` for a sandbox that runs until it is stopped.
- Derive a name from the record a sandbox works for. A repeated launch then
  finds the first sandbox instead of starting another.
- Only `SandboxRefusedError` is final. After `SandboxUnavailableError` the
  call may have taken effect, so repeat it with the same name. Nothing is
  retried for you.
- Calls block and release the GIL. In async code, use `asyncio.to_thread`.

Every provider enforces the CPU and memory limits and the variables. Anything
else is an
[option](https://github.com/hiloopai/covalence/blob/main/crates/app/sandbox/README.md#provider-contract),
named after the field that asks for it. A provider lists those it can enforce in
`capabilities().options` and refuses any other with `UnsupportedOptionsError`:

```pycon
>>> from covalence.sandbox import Docker, UnsupportedOptionsError
>>> sorted(Docker().capabilities().options)
['cwd', 'deny_egress', 'labels', 'lifetime_seconds', 'secret_env', 'startup_seconds', 'unbounded']
>>> try:
...     Docker().launch(name, spec)
... except UnsupportedOptionsError as error:
...     sorted(error.options)
['gpu', 'internet']

```

Any object with the methods of `SandboxProvider` is a provider. Inherit from it
to have `suspend` and `resume` refuse. This one only records what it was asked:

```pycon
>>> from covalence.sandbox import ProviderCapabilities, SandboxProvider, Status
>>> class Recorder(SandboxProvider):
...     def __init__(self):
...         self.running = {}
...     def capabilities(self):
...         return ProviderCapabilities({"gpu", "internet", "lifetime_seconds", "secret_env"})
...     def launch(self, name, spec, /):
...         spec.check(self.capabilities())
...         self.running.setdefault(name, spec)
...         return Status("up")
...     def status(self, name, /):
...         return Status("up" if name in self.running else "missing")
...     def stop(self, name, /):
...         self.running.pop(name, None)
>>> provider = Providers({"recorder": Recorder()}).select("recorder")
>>> provider.launch(name, spec)
Status('up')
>>> provider.stop(name)
>>> provider.status(name)
Status('missing')

```

### Sandbox and task records

`covalence.sandbox` also has the records that name a sandbox and what it
starts from. `covalence.tasks` has those of a task that runs in a sandbox of
its own, and the lifecycle both share. Each record checks its fields and
works with `put_typed` and `get_typed`.

```pycon
>>> from covalence import Cas
>>> from covalence.cas import put_typed
>>> from covalence.sandbox import Environment, Policy, Startup
>>> from covalence.tasks import Event, Harness, Lifecycle, ResolvedTask, TaskRoot, TaskSpec
>>> from datetime import UTC, datetime
>>> store = Cas.memory()
>>> startup = put_typed(store, Startup("/workspace", setup=["make", "deps"]))
>>> policy = put_typed(store, Policy(cpu_millis=2000, memory_mib=4096))
>>> image = store.put_value("an image record")
>>> environment = put_typed(store, Environment(image, startup, policy))
>>> harness = put_typed(store, Harness(store.put(b"program"), store.put(b"{}")))
>>> spec = put_typed(store, TaskSpec(environment, harness))
>>> run = TaskRoot(spec)  # A random nonce: keep the root to retry this run.
>>> run.cid() == TaskRoot(spec).cid()
False
>>> task = ResolvedTask.load(store, put_typed(store, run))
>>> task.startup.setup
('make', 'deps')
>>> state = Lifecycle(run.cid())
>>> expiry = datetime(2026, 1, 31, tzinfo=UTC)
>>> state.apply(Event.requested(run.cid(), "ready", expires_at=expiry))
>>> state.state
'queued'
>>> state.apply(Event.settled("ready"))
>>> state.state
'ready'

```

- `Lifecycle.admit` says whether a request is new or repeats the last one,
  and raises `ConflictError` if the state does not allow it.
- `View` is the current state as JSON for clients.
- `TaskHistory(store, id)` appends events. Open its returned head with
  `TaskHistory(store, id, head)` to replay or with
  `covalence.events.EventIndex(store, head)` to inspect the ordered links.
- A CID is a name, not a permission. Check that a caller can use a sandbox
  or task before looking it up.

### Directory snapshots on Unix

`import_snapshot` and `export_snapshot` work with any synchronous `CasClient`.
They use the [v1 directory format](https://github.com/hiloopai/covalence/blob/main/crates/cas/fs/README.md#directory-format-v1)
with one DRISL BLAKE3 block per directory and one raw BLAKE3 block per file.
The root names file bytes, byte names and empty directories. Permissions and
timestamps do not affect it. The [Vfs tree profile](#filesystem-trees) has
different root CIDs and supports symbolic links and executable files.

```pycon
>>> from pathlib import Path
>>> from tempfile import TemporaryDirectory
>>> from covalence import Cas
>>> from covalence.cas import export_snapshot, import_snapshot
>>> store = Cas.memory()
>>> with TemporaryDirectory() as scratch:
...     base = Path(scratch).resolve()
...     source, copy = base / "src", base / "copy"
...     source.mkdir()
...     _ = (source / "data").write_bytes(b"original")
...     root = import_snapshot(store, source, exclude=["build/cache"], max_files=10)
...     export_snapshot(store, root, copy)
...     assert import_snapshot(store, copy) == root
...     _ = (copy / "data").write_bytes(b"edited")
...     assert import_snapshot(store, copy) != root

```

- Keep the source stable during import. A scan has no point-in-time
  guarantee. Exclusions match exact paths relative to the root and skip
  whole subtrees. An included symlink, multiply linked file or special file
  fails the scan.
- Both functions refuse symlinks and `..` in host paths. Snapshot paths have
  at most 64 slash-separated components. Each name is 1 to 255 bytes and
  cannot be `.` or `..`, or contain a slash, backslash, colon or NUL.
- Defaults are `max_files=10_000`, `max_entries=20_000` (files and directories
  below the root), `max_file_bytes=32 << 20` and `max_bytes=256 << 20` (sum of
  file lengths). Every included path counts, even when content repeats.
  Exceeding a limit raises `ValueError`. A client can allocate a whole block
  before its length is checked.
- Import checks every raw write receipt and reads back each distinct block
  after the last write. Failure can leave blocks in the store.
- Export verifies the complete snapshot in memory before creating a new
  directory under a trusted parent. Files have mode 0644 and directories
  0755. An existing destination raises `FileExistsError`. A local write
  failure can leave partial output.
- A bad receipt, missing readback, digest mismatch or invalid manifest
  raises `IntegrityError`. A missing block during export raises `StoreError`.
  Exceptions from the client propagate.

### Immutable v1 directories

`Tree` builds one directory from child links without a host filesystem.
It uses the same [Rust v1 codec](https://github.com/hiloopai/covalence/blob/main/crates/cas/fs/README.md#directory-format-v1)
as directory snapshots. Build from the leaves up.

```pycon
>>> from covalence import Cas, Tree
>>> store = Cas.memory()
>>> file = store.put(b"hello")
>>> sub = Tree([(b"message", "leaf", file)]).store(store)
>>> top = Tree([(b"docs", "directory", sub)])
>>> root = top.store(store)
>>> root == top.cid() and Tree.load(store, root) == top
True
>>> Tree.decode(top.encode()).child(b"docs") == (b"docs", "directory", sub)
True
>>> [path for path, kind, cid in top.walk(store, max_entries=10)]
[b'docs', b'docs/message']

```

- `children` is a tuple in unsigned byte order. Names must be unique and
  nonempty. They cannot be `.` or `..`, or contain a slash or NUL.
  The codec preserves every other byte. Snapshot export has the stricter
  host rules described above.
- `mode="bytes"` takes raw leaf links. `mode="dasl"` takes DRISL leaf
  links. Both accept BLAKE3 or SHA-256. Each subdirectory chooses its
  own mode and has a DRISL BLAKE3 CID.
- `Tree.from_block(cid, data)` checks bytes already in memory and
  recognizes v1 directories among other blocks. Raw blocks and unrelated
  DRISL values return `None`. Corrupt blocks and malformed v1 directories
  raise `IntegrityError`.
- `store` checks the raw receipt and reads back one directory. `load`
  checks that directory's CID and encoding. Missing roots return `None`.
  Neither operation reads children.
- `walk` visits each path in depth-first order, including repeated links
  and empty subdirectories. It verifies subdirectory blocks as it descends
  and yields leaf links without fetching them. `max_entries` limits the
  number of paths. Each directory is read whole. To verify all reachable
  blocks, including leaf contents, also exhaust `covalence.cas.walk_blocks`.

### Content-addressed checks

`covalence.checker` exposes the [Rust checker contract](https://github.com/hiloopai/covalence/blob/main/crates/cas/checker/README.md).
Its four immutable records work with `put_typed` and `get_typed` without
Pydantic. Constructors validate fields and link formats. Creating or storing
a request does not fetch its inputs or run the checker.

- `OciChecker` pins an [OCI image manifest](https://github.com/opencontainers/image-spec/blob/v1.1.1/descriptor.md#digests)
  by SHA-256 digest. Argument lists, fixed environment overrides and resource
  bounds contribute to the checker CID.
- `CheckRequest(checker, inputs)` links a DRISL checker specification and
  any number of named blobs, DRISL values or directory snapshots.
- `CheckResult` links the request and an optional DRISL output. Its
  `Verdict` is `pass`, `fail`, `error`, `timeout` or `inconclusive`.
  Text diagnostics and integer metrics also contribute to the result CID.
- `CheckRun` links the result, an optional raw log and named artifacts.
  Changing the exit code or elapsed time changes only the receipt CID.

A theorem request uses the same named inputs. Omitted `solution` and `proof`
links are absent from the map. This example uses a placeholder image digest
and proposes two factors of 221.

```pycon
>>> from covalence import Cas
>>> from covalence.cas import get_typed, put_typed
>>> from covalence.checker import CheckRequest, OciChecker
>>> store = Cas.memory()
>>> checker = put_typed(store, OciChecker("sha256:" + "01" * 32))
>>> n, d, q = (store.put_value(i) for i in (221, 13, 17))
>>> request = CheckRequest.theorem(checker, n, solution=d, proof=q)
>>> cid = put_typed(store, request)
>>> get_typed(store, cid, CheckRequest) == request
True
>>> named = CheckRequest(checker, {"proof": q, "solution": d, "problem": n})
>>> put_typed(store, named) == cid
True

```

Each v1 record is a DRISL map with an exact `type` tag and all fields,
including defaults. Missing fields, extra fields and unknown versions fail
schema validation. Rust and Python share [wire examples and CIDs](https://github.com/hiloopai/covalence/blob/main/crates/python/tests/checker-v1.json).

To run a check, implement the synchronous `CheckerRunner` protocol with
`run(request: CheckRequest, cas: CasClient, /) -> CheckRun`. The runner
must select the implementation, verify inputs and enforce any limits.
Store the request and result with `put_typed`, then return a receipt
linking the result. A receipt is unsigned. The [example runner](https://github.com/hiloopai/covalence/blob/main/crates/python/tests/test_checker_runner.py)
checks a repository snapshot against a reference blob and saves the
edited tree as an artifact.

### Files and streams

- `Cas.put_file(path)` stores a file and returns its raw BLAKE3 `Cid`, as
  `put` does.
- `Cas.put_from(cid, chunks, length)` stores a block from an iterable of
  bytes, such as a request body, and returns its raw BLAKE3 `Cid`. It reads
  and checks every byte, even if the block already exists, so success shows
  the caller had the bytes, not only the CID. Its bytes must match `length`
  and the BLAKE3 `cid`, and `chunks` must end there. A hash mismatch
  (`IntegrityError`), too few or too many bytes (`ValueError`), or a source
  exception publish no new block.
  Source exceptions propagate unchanged unless cleanup also fails, in which
  case `StoreError` reports that failure with the source as its `__cause__`.
- `Cas.get_file(cid, path)` writes the block to a file and returns its
  length, or `None` if missing.
- `Cas.put_fileobj(file, max_bytes=..., expected_length=...)` stores a
  caller-owned, seekable binary file object. It reads from offset zero twice,
  checks the complete source on both passes even when deduplicating, and
  leaves it open at EOF on success. The caller must keep the source unchanged
  and exclusively owned until it returns; the method creates no snapshot.
  `max_bytes` caps the accepted source length; `expected_length`, if given,
  must match it exactly. A length violation raises `ValueError` before a new
  block is published. A pass may read one extra byte to check the end.
- `Cas.get_to(cid, writer, max_bytes=..., expected_length=...)` writes to a
  caller-owned binary file object and returns the length, or `None` if missing.
  It checks all bytes against the CID, caps the bytes the writer accepts, and
  checks the optional exact length. It handles short writes and never seeks,
  flushes or closes the writer. A failure may leave partial or unchecked bytes
  there: write to private staging and publish only after a successful return.
- These limits govern source length and output bytes, not the memory a backend
  uses before reading or writing. Python callback transfers are at most 1 MiB.
- `put_file`, `put_fileobj`, `put_from`, `get_file` and `get_to` stream on `Cas.kv` over `Kv.s3`,
  holding up to 16 part payloads at a time, or as many as
  `Kv.s3(..., concurrency=n)` says; blocks over 78 GiB go up in larger parts.
  Upload parts start at 8 MiB; read ranges stay at 8 MiB. Set
  `upload_buffer_bytes=` to enforce a shared upload payload budget.
  Other stores, including `Cas.kv(Kv.memory())`, hold the block in memory.
- A create-only write can reuse a block without checking its stored bytes.
  Returning a CID does not freshly verify an existing block: use a checked
  read, such as `get_to`, when that guarantee is needed.
- `put_file` reads the file twice, to hash it and to store it, and stores the
  bytes it hashed. If they changed in between it raises `IntegrityError`,
  and if the file got shorter `OSError`, storing nothing either way. Bytes
  appended in between are not stored.
- `get_file` checks the bytes against the CID in a private temporary file
  beside `path`. That file replaces `path` only once the check passes, so a
  missing block or a failed check (`IntegrityError`) leaves `path` as it
  was. The new file has the permissions of the file it replaces, or those
  the umask gives a new file.

Use an already-open file without exposing its path:

```pycon
>>> import io
>>> source = io.BytesIO(b"hello")
>>> cid = cas.put_fileobj(source, max_bytes=5, expected_length=5)
>>> sink = io.BytesIO()
>>> cas.get_to(cid, sink, max_bytes=5, expected_length=5)
5
>>> sink.getvalue()
b'hello'
>>> Cid.of_fileobj(sink, max_bytes=5, expected_length=5) == cid
True

```

An integer file descriptor can be wrapped with `os.fdopen(os.dup(fd), "wb",
buffering=0)` for downloads, or `"rb"` for uploads. Close that wrapper when
finished; the original descriptor remains open. Duplicates share a file
position, so the caller must also keep the original descriptor exclusively
owned during the operation.

## Filesystem trees

`Vfs.import_dir(cas, directory)` imports a stable Unix directory into the
experimental [source-tree profile](https://github.com/hiloopai/covalence/blob/main/crates/cas/vfs/README.md). It keeps byte names,
empty directories, file contents, owner execute bits and symbolic link targets.
Reopen a tree with `Vfs(cas, root)` to read it after the source directory changes.

```pycon
>>> from pathlib import Path
>>> from tempfile import TemporaryDirectory
>>> from covalence import Cas, Vfs
>>> cas = Cas.memory()
>>> with TemporaryDirectory() as directory:
...     path = Path(directory) / "message"
...     _ = path.write_bytes(b"first")
...     first = Vfs.import_dir(cas, directory)
...     _ = path.write_bytes(b"second")
...     second = Vfs.import_dir(cas, directory)
>>> first.read(b"message"), second.read(b"message")
(b'first', b'second')
>>> [name for name, _ in first.list(b"")]
[b'message']
>>> first.diff(second) == [(b"message", second.lookup(b"message"))]
True

```

## SQLite databases

`SqliteDatabase` opens a SQLite database file that a `Cas` holds under its
CID. The database is read-only, and is never copied to a path of its own.

```pycon
>>> import sqlite3
>>> from covalence import Cas, ChunkManifest, SqliteDatabase
>>> source = sqlite3.connect(":memory:")
>>> _ = source.execute("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)")
>>> _ = source.executemany("INSERT INTO notes (body) VALUES (?)", [("first",), ("second",)])
>>> source.commit()
>>> data = source.serialize()
>>> source.close()
>>> store = Cas.memory()
>>> database_cid = store.put(data)
>>> database = SqliteDatabase.open(store, database_cid)
>>> with database.connect() as connection:
...     connection.execute("SELECT body FROM notes WHERE id = ?", (2,)).fetchall()
[('second',)]

```

`SqliteDatabase.open(cas, cid)` returns `None` if the store lacks `cid`.
A CID is the hash of all the bytes, so it can be checked only with all the
bytes at hand. `verify=` says what to do about that:

- `"download"`, the default, does not trust the store. It downloads all the
  bytes to a private temporary file and checks them against `cid` before
  SQLite reads any; other bytes raise `IntegrityError`. It accepts at most
  `max_bytes=` bytes, 1 GiB by default, and needs a BLAKE3, SHA-256 or SHA-1
  CID.
- `"trusted-ranges"` fetches only the byte ranges that queries read, as
  `Cas.get_range` gives them, and checks nothing against `cid`. Use it only
  for a store trusted as much as a local file.
- A `ChunkManifest` fetches ranges and checks every chunk against the
  manifest before SQLite sees it, so the store need not be trusted. The
  manifest holds the digest of each fixed-size chunk of the database, and
  must itself come from somewhere trusted, such as a CID you trust:

  ```pycon
  >>> manifest = ChunkManifest.of(data, chunk_size=4096)
  >>> manifest
  ChunkManifest(size=8192, chunk_size=4096, hash='blake3')
  >>> trusted = manifest.put(store)
  >>> checked = SqliteDatabase.open(store, database_cid, verify=ChunkManifest.load(store, trusted))
  >>> connection = checked.connect()
  >>> connection.execute("SELECT count(*) FROM notes").fetchone()
  (2,)
  >>> checked.stats()["fetches"]
  1

  ```

- `"blake3-ranges"`, ranges proven against a BLAKE3 CID itself, is not
  supported yet. It raises `UnsupportedError` and never falls back to
  another mode.

When ranges are read, three options decide what that costs. `stats()` counts
the reads and the requests, to compare them on your own queries:

- `block_size=` is the unit that is fetched and cached: 4096 bytes by
  default, or the manifest's chunk size.
- `fetch=` sizes a request when a read misses the cache: `"read-ahead"` (the
  default) fetches 64 KiB where reads begin and four times as much each time
  they go on from there, up to `fetch_bytes=` (4 MiB by default); `"aligned"`
  fetches fixed windows of `fetch_bytes=`; `"exact"` fetches only what is
  read. `set_fetch` changes it on an open database, such as before a scan.
- `cache=` keeps fetched blocks for all connections: `"memory"` (the
  default, 32 MiB), `"file"` or `"none"`, holding up to `cache_bytes=`. A
  cache smaller than the database keeps a request to a quarter of what it
  holds.

Connections and cursors follow DB-API (PEP 249) where a read-only database
has use for it: `execute`, `fetchone`, `fetchmany`, `fetchall`, `description`,
iteration and `close`.

```pycon
>>> cursor = connection.execute("SELECT id, body FROM notes WHERE body LIKE :start", {"start": "f%"})
>>> [column[0] for column in cursor.description], list(cursor)
(['id', 'body'], [(1, 'first')])
>>> connection.execute("DELETE FROM notes")
Traceback (most recent call last):
    ...
covalence.SqliteError: attempt to write a readonly database (8)
>>> connection.close()

```

- These are not `sqlite3` connections: Python's `sqlite3` module uses a
  SQLite library of its own, which cannot read from a store.
- Every write to the database raises `SqliteError`, as do `ATTACH` and
  `VACUUM INTO`: a connection opens no other database. Temporary tables can
  be written, and stay in local temporary storage.
- `execute` runs one statement to its end and keeps its rows in memory until
  they are fetched.
- A connection can be used from any thread and runs one statement at a time;
  open one for each thread to read in parallel.
- A read that fails raises its cause: `IntegrityError` for bytes a manifest
  refused or a store that gave too few, `StoreError` for a store that failed.
- A store without ranges of its own, such as a compressed `Cas.kv`, reads
  the whole value for each range: download from those instead.

## Blobs and facts

- `Blob` is bytes read whole or by range:
  - `Blob(data)` holds a snapshot of `data` in memory, and `Blob(blob)`
    shares `blob`'s source;
  - `size()`, `read_range(start, length)` and `read_all()` are not checked,
    and ranges are clipped at the end;
  - a `read_range` returning more than `length` bytes raises `StoreError`;
  - `slice(start, length)` is a blob over the same bytes;
  - copies keep their class and share the source.
- `Blob` can be subclassed, but its methods are not virtual: an override in
  Python changes only what Python callers see, while `fact` and `slice` read
  the Rust blob underneath.
- `Blob.fact(cid)` reads the blob once and returns a `BlobFact` for exactly
  `cid`, checked, or `None` if the bytes do not hash to it:
  - it checks SHA-1, SHA-256, SHA3-256 and BLAKE3 CIDs;
  - a digest over 32 bytes, such as SHA-512's, raises `ValueError`;
  - another hash, or a digest length the hash does not give, raises
    `UnsupportedError`.
- `Fact` is an interface for bytes and the `Cid` they claim to hash to: `cid`
  and `value()`, which decodes the bytes as the CID's codec says. `BlobFact`
  is checked; `isinstance(x, Fact)` alone proves nothing.
- `BlobFact` is a `Fact` and a `Blob` of its bytes, with `data` too. It
  compares and hashes by fact, and cannot be subclassed.
- `BlobFact.of(data)` hashes `data` with BLAKE3. A fact asked for its own
  hash and digest under another codec is relabelled, not hashed again.

## Errors

- Bad input raises `ValueError` or `TypeError`, or `OverflowError` for an int
  below 0 or of 2**64 or more where a size, offset or code is expected.
- Other failures raise a subclass of `covalence.Error`:
  - `IntegrityError` (also a `ValueError`) when a block, its CID or its
    encoding fails an integrity check.
  - `SchemaError` (also a `ValueError`) when a typed record fails schema
    validation or cannot round-trip through DRISL on write.
  - `covalence.refs.RefConflictError` when a name is not in the state that a
    write expects.
  - `covalence.repo.RepoConflictError` when a record or repository is not in the
    state that a write expects.
  - `covalence.tasks.ConflictError` when a sandbox's or task's state does not
    allow a request or event.
  - `covalence.sandbox.SandboxRefusedError` when a sandbox can never be
    launched as described, its subclass `UnsupportedOptionsError` when the
    provider lacks an option, and `SandboxUnavailableError` when the outcome
    of a call is unknown.
  - `StoreError` (also an `OSError`) when a store's storage fails;
  - `DeniedError` and `UnavailableError` specialize `StoreError` for access
    failures and outages. They also inherit `PermissionError` and
    `ConnectionError`, respectively.
  - `UnsupportedError` (also a `NotImplementedError`) for an unsupported
    operation, such as hashing with an unknown function.
- A local file that cannot be read or written raises `OSError`.

## Tracing calls

`instrument_telemetry()` records an [OpenTelemetry](https://opentelemetry.io/docs/concepts/signals/traces/)
span for each store and sandbox call. It uses the global tracer provider, or
the `tracer` you pass, and needs the `opentelemetry-api` package:

```pycon
>>> from covalence import instrument_telemetry, uninstrument_telemetry
>>> from opentelemetry.sdk.trace import TracerProvider
>>> from opentelemetry.sdk.trace.export import SimpleSpanProcessor
>>> from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter
>>> exporter, provider = InMemorySpanExporter(), TracerProvider()
>>> provider.add_span_processor(SimpleSpanProcessor(exporter))
>>> instrument_telemetry(tracer=provider.get_tracer("app"))
>>> Cas.memory().get(Cid.of(b"absent"))
>>> uninstrument_telemetry()
>>> [span] = exporter.get_finished_spans()
>>> span.name, span.attributes["covalence.hit"], span.attributes["covalence.outcome"]
('cas.get', False, 'ok')

```

With [Logfire](https://logfire.pydantic.dev/), call `logfire.configure()` and
then `covalence.instrument_telemetry()`.

- Spans are named after the method: `cas.*` for `Cas`, `VerifiedCas` and
  `CachedCas`, `cas.flush` for `WriteBatch`, `cas.get_typed` and `cas.put_typed`,
  and `sandbox.*` for `Gateway` and `Docker`. `info`, `stats` and `capabilities`
  have none.
- One call is one span, however many blocks it reads. Calls that a Python
  client, reader or writer makes back into Covalence are its children.
- A span is a child of the caller's current one, also through `AsyncCas`.
- `covalence.provider` is the class in lowercase. `covalence.outcome` is `ok`,
  `error` or `cancelled`, and `error.type` names the exception. A read that
  `AsyncCas` abandons still ends with its own outcome.
- An argument that is refused before the call starts has no span. The span of
  `get_typed` ends before your schema validates the record.
- [The full list of attributes](https://github.com/hiloopai/covalence/blob/main/crates/lib/telemetry/README.md)
  has sizes, hits and the resources of a launch. No span has CIDs, content, keys,
  paths, commands, variables, tokens or error messages.
- An exception in the tracer goes to `sys.unraisablehook` and never fails the
  call.

## Developing

- `glu build` builds the `covalence` wheel into `target/glu/wheels/`.
- `glu test` installs it and the test requirements in a fresh venv, then runs
  [pytest boundary tests](https://github.com/hiloopai/covalence/blob/main/crates/python/tests/README.md) and the separate prebuilt SQLite interop lane.
- With the test requirements installed, run
  `python -m mypy --config-file crates/python/pyproject.toml` from the repository
  root. CI runs this strict source check alongside the installed-wheel type
  checks. It includes new files by default. The configuration lists the
  older test files still awaiting annotations.
- Classes are named after the Rust types they wrap.

### Benchmarks

`glu bench` times these with the Rust benchmarks. See the
[benchmarking guide](https://github.com/hiloopai/covalence/blob/main/docs/benchmarking.md)
for the measures and for how to run or add one.

- `python_client` reads and writes the four shared workloads through
  `VerifiedCas` and `CachedCas`.
- `python_prolly` edits and reads a map of 16,384 event links. It makes 64
  evenly spaced replacements and 256-row scans. The `scan_diff` baseline scans
  both maps with Python and assumes identical key sets.
- Each edit starts with the old map in memory. Full builds use prepared sorted
  rows.

The `cold` Prolly cases reopen a read-only SQLite store that contains only
reachable blocks. Setup, copying and opening the store are untimed. The OS page
cache is left alone.

- `cold_verify` checks the tree. `cold_replay` also reads every row.
- `cold_rebuild` reads every row and bulk-builds the map in fresh memory.
- `cold_verify_graph` checks the tree and walks all linked event blocks.

## Documentation

The compiled module is the private `covalence._native`; users import
everything from `covalence`. PyO3's typing guide recommends a hand-written
stub; this package writes its stub by hand and checks it against `__doc__`:

- Rust `///` comments are the source. PyO3 makes them `__doc__`, with
  signatures from the Rust arguments. Python code in `covalence/` keeps its
  own docstrings.
- `_native.pyi` repeats each docstring word for word, since editors read the
  stub and cannot see a compiled module's `__doc__`. `tests/test_docs.py`
  fails if the two differ, or if the stub lacks a public member.
- Classes and exceptions set their module to `covalence` (`#[pyclass(module
  = "covalence")]`), so they show as `covalence.Name`, never
  `covalence._native.Name`. `_native` itself is not documented.
- Every class, method, property and exception in `covalence.__all__` has a
  docstring. Examples are `>>>` doctests. `tests/test_docs.py` runs them,
  and this README's, as individually parametrized pytest cases through `doctest.DocTestRunner`.
- [`docs/python`](https://github.com/hiloopai/covalence/tree/main/docs/python)
  builds the docstrings into HTML with Sphinx, for Read the Docs.

## Prebuilt wheels

`.github/workflows/python-wheels.yml` builds abi3 wheels (CPython 3.11 and
later) for manylinux_2_28 x86_64 and aarch64 and macOS arm64, and an sdist,
and runs `tests/` against each wheel. Pull requests and pushes keep them as
workflow artifacts. A release tag must match the workspace version, such as
`0.1.0-dev.25`. The files carry its PEP 440 form, `0.1.0.dev25`.

- `v<version>` attaches them to that GitHub release. In the public
  `hiloopai/covalence` repository it also publishes them to PyPI, and
  `.github/workflows/crates.yml` publishes the crates to crates.io.
- `python-v<version>` only attaches them to the GitHub release.

To release the Python files on GitHub only, tag the release commit in
`hiloopai/covalence`.

```sh
git tag python-v0.1.0-dev.25 && git push origin refs/tags/python-v0.1.0-dev.25
```

## Tree capture and transfer on Unix

```python
from covalence import Cas, tree

identity = tree.hash("source-dir")
receipt = tree.copy_to(Cas.sqlite("a.db"), "source-dir", "import-1")
```

`identity.kind` distinguishes a tree root, flat file bytes, and a layout
manifest. Hashing a directory keeps its distinct blocks in memory and opens no
destination store. Both commands report their source consistency; a host scan
is **not point-in-time**, even when the directory happens not to change.
The versioned source profile is `tree.PROFILE`.

Use `tree.snapshot(source, require="point-in-time")` to refuse a live scan.
A readable, verified `Vfs` root supplies an immutable cut. To use a host path
in strict mode, pass `quiescent=True` only if you guarantee the entire source
is unchanged throughout capture. This adapter has no automatic host snapshot
provider or mounted-workspace journal connector. It does not turn a read-only
mount or matching scans into evidence of an atomic cut.

Copy accepts a host path, the returned `TreeSnapshot`, or a `Vfs` from a
different store. The destination is file-backed `Cas.sqlite`; the private
`:memory:` selector cannot supply a durable receipt. Reuse the same ID, source
selector and capture options to recover the original receipt after a lost
reply, even if the source has moved. Recovery verifies the saved destination
closure and fails if it is missing or damaged. Use a new ID to measure actual
reuse. Durable here means a verified closure followed by a synchronized local
SQLite commit, not replication or retention.
On macOS, tree copies to databases in the same directory run one at a time.
`tree.restore(Vfs(Cas.sqlite("b.db"), receipt.root), "fresh-dir")` restores
from a second store once that store holds the closure. The source profile
preserves raw names, bytes, symlink targets, empty directories and the owner
execute bit, not arbitrary mode bits or other Unix metadata.

## Experimental Lean tooling

`covalence.LeanExport` reads Lean-NDJSON 3.1.0, extracts structural declaration
dependencies and converts to linked DRISL blocks. `covalence.lean.put_export` and
`get_export` persist those graphs through any Covalence CAS. `check_nanoda` runs
an explicitly pinned executable with an axiom policy and deadline; its JSON
outcome distinguishes acceptance, policy rejection, decline, failure and timeout.
The default allowlist is empty. To approve an axiom, compute
`trusted_export.axiom_closure_digest(name)` from a trusted reference export and
pass `allowed_axioms=[(name, digest)]` when checking the candidate export.

`from covalence import lean_graph as lg` exposes database extraction, filtered
views, dependency cones, Rust analyses and optional NetworkX/NumPy/Arrow
conversions. The wheel has no mandatory dependency on those optional packages.
See [Lean tooling](../lean/README.md), [the port inventory](../lean/PORT.md) and
[example scripts](../lean/scripts) for supported versions and limitations.
