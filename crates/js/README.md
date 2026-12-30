# @hiloopai/covalence-js

JavaScript bindings for Covalence content-addressed stores, compiled to
WebAssembly with [wasm-bindgen](https://wasm-bindgen.github.io/wasm-bindgen/).
They run where WebAssembly and web streams do, such as Node.js and Cloudflare
Workers. The bindings exist only on `wasm32`; on other targets the crate is
empty.

## Terms

- A content-addressed store (CAS) keeps blocks of bytes under keys computed
  from the bytes.
- A [CID](https://dasl.ing/cid.html) (content identifier) names a hash
  function, the hash's digest of the bytes, and a codec. `Cas.put` returns
  raw [BLAKE3](https://github.com/BLAKE3-team/BLAKE3-specs) CIDs, such as
  `bafkr4ihkr4ld3m4gqkjf4reryxsy2s5tkbxprqkow6fin2iiyvreuzzab4` for `hello`.

- [DASL](https://dasl.ing/) defines data values and links between blocks.
  [DRISL](https://dasl.ing/drisl.html) is the canonical binary encoding.
  BDASL extends the strict DASL link rules to accept BLAKE3 links alongside
  SHA-256 links.

## Pieces

- `Cas`: the Rust `KvCas` over storage the host provides as a `HostStorage`
  object (`get`, `size`, `putNew`, `putNewFrom`, `getStream`). Block keys,
  CIDs and checks are the Rust library's: `hello` lies under
  `blake3/5khrmpntq2bjexseshc6ldklwnig56gbj23yvbxjbdcwestheahq/bytes`, after
  any prefix.
- `Cas.putFrom` and `Cas.getStream` stream blocks as `ReadableStream`s. Each
  side is read only as the other reads, and the last chunk is held back until
  the bytes match the CID, so a mismatched upload stores nothing and a corrupt
  block errors in place of its last chunk.
- `Cas.putFrom` reads and checks every byte, even if the block already
  exists, so success shows the caller had the bytes, not only the CID.
- `Cas.putFrom` takes the block's CID before its bytes, because the key is
  derived from it. A caller that does not know the CID has the client
  declare it, which `putFrom` checks, or stages the bytes itself while a
  `Hasher` hashes them, then calls `putFrom` with the CID it gives. The
  binding never stages a block to compute its CID.
- `Hasher`: the raw BLAKE3 CID of bytes fed chunk by chunk, holding only
  the hash state.
- `DigestAccumulator`: measures an unknown byte stream's exact length and
  SHA-256, BLAKE3 or both, with an optional byte limit.
- `Verifier`: checks a stream against a CID and length, chunk by chunk.
- `parseCid`, `formatCid` and `blake3Cid`: CIDs between text and bytes, and
  the CID of some bytes.

Objects of the `Cas`, `MemoryLruCache`, `Hasher`, `Verifier`, `DigestAccumulator`,
`ProllyMap`, `ObjectIndex` and `TaskLifecycle` classes hold WebAssembly memory. Call
`free()` when done with one.

## Import-free WebAssembly

The separate `/wasm` entry point uses the platform WebAssembly API.
It needs no package initialization or native engine.

```js
import { WasmRuntime } from "@hiloopai/covalence-js/wasm";

const runtime = new WasmRuntime({ outputBytes: 1024 });
const compiled = runtime.compile(source);
const answer = compiled.run(Uint8Array.of(0, 255));
```

- In Node, supply a `Uint8Array` with the [core v1 byte ABI](https://github.com/hiloopai/covalence/blob/main/crates/lib/wasm/README.md).
  The default binary limit is 8 MiB. Both transfer limits default to 1 MiB.
- With Cloudflare WorkerLoader, validate the original bytes against the
  profile before loading. Pass the imported `WebAssembly.Module` directly.
  The platform hides its bytes, instruction set and full signatures.
  The adapter checks imports, export kinds, function arity and returned
  values. Explicit binary size limits require the original bytes.
- Every run creates a fresh instance, including its start function.
  Execution is synchronous and can loop forever. Use external isolation
  and resource controls for untrusted code. Requests for fuel, time,
  cancellation, linear memory or table limits throw `Unsupported` before
  instantiation. The platform may preserve arithmetic NaN payloads.
- Catch `WasmError` and read `kind` for the shared failure, `code` for the
  JavaScript category and `cause` for any original exception. Diagnostics
  can contain guest data. An optional second constructor argument receives
  only the operation name and bounded outcome attributes.

## Caching

`cas.withCache(budget, ttl?)` returns a client over the same host with a
fresh, private block cache. After a successful write or verified read,
it can reuse those bytes up to the payload budget in bytes. A hit
verifies the bytes but bypasses current host access and availability
checks. Use the original client for a fresh read. `size`, `getStream`
and `putFrom` always go to the host.

`new MemoryLruCache(budget, ttl?)` holds JavaScript values by reference
under string keys. Its budget and costs are nonnegative 32-bit integers.
A zero budget disables retention.

- `get(key, fallback?)` refreshes recency. `set(key, value, options?)`
  replaces an entry. `getOrSet(key, loader, options?)` calls the loader
  synchronously on a miss.
- Options can override the `cost` and fixed lifetime `ttl` in seconds.
  Buffers and views cost their byte length by default. Other values cost
  one. The minimum charge is one.
- `has(key)`, `pop(key, fallback?)`, `delete(key)`, `clear()` and
  `size` manage entries. `stats()` returns a frozen snapshot of hits,
  misses, evictions, entries, weight and budget.

## Chunked files and linked blocks

`putFile` stores raw BLAKE3 blocks and returns the DRISL CID of the
`covalence.chunked-file.v1` manifest by default. Supply the known size in bytes
and SHA-256 digest as a 32-byte `Uint8Array`. The default and maximum
block size is 4 MiB. A manifest holds up to 65,536 links, including
repeats. A failed write can leave blocks in the store.

```js
const client = cas.withCache(32 << 20);
try {
  const root = await client.putFile(source, { size, sha256, blockSize: 1 << 20 });
  const file = await client.getFile(root);
  if (file) await file.body.pipeTo(destination);
} finally {
  client.free();
}
```

Set `recordBlockSize: true` in `putFile` options to write a
`covalence.chunked-file.v2` manifest with the integer `block_size`.
This changes the manifest CID, not the blocks. Older readers reject v2.
`getFile` reports `blockSize` in bytes for v2 and `null` for v1.

`await client.getFileRange(root, start, end)` returns a `Uint8Array`
for `[start, end)`, or `null` for a missing manifest. Trust the manifest
for the layout. V2 fetches only intersecting blocks; v1 scans from the
beginning through the requested end. Both check block CIDs and lengths,
not the whole-file SHA-256.

`getFile` returns `null` for a missing manifest. Each block is checked
before delivery. Read the stream to completion to check the file's length
and SHA-256. Discard partial output on error.

`cas.walkBlocks(roots, { maxBlocks, maxBytes })` returns a
`ReadableStream` of `{ cid, bytes }` pairs. It verifies blocks and
follows native DRISL links in breadth-first order. Each full CID counts
once, including its codec. The count limit includes queued links. Both
the walk and file reads can fetch a whole block before checking its size.

## Browsing stored records

A `Cas` can use read-only storage that provides `get` and `size`. All
map and index reads, including `verify` and `diff`, check the blocks they
fetch against their CIDs. `ProllyMap.empty` and `ProllyMap.build` use
`putNew` to persist the resulting map.

```js
const map = await ProllyMap.open(cas, mapRoot);
try {
  const entries = await map.range({ prefix: new Uint8Array([0x61]), limit: 25 });
  const verification = await map.verify();
} finally {
  map.free();
}
```

- `encodeDrisl` and `decodeDrisl` convert DASL values, using `Uint8Array`
  for bytes and `bigint` for signed 64-bit integers outside JavaScript's
  safe integer range. A single-key object of the form `{ "/": "<cid>" }`
  represents a link when the CID is accepted by BDASL. An object decoded
  from a literal map of that shape re-encodes as a map. Decoding defaults to
  `"bdasl"` and also accepts `"strict"` and `"lenient"`. Lenient currently
  accepts the same wire values as BDASL.
- `ProllyMap` uses bytewise key order. Range starts are inclusive, ends are
  exclusive, and a prefix intersects any other bounds. `has` distinguishes
  a stored null from an absent key. `diff` reports changes from the receiver
  to the other map and skips equal subtrees.
- `ObjectIndex` browses v1 and v2 snapshots. Object bindings carry a content
  CID. Domain-local numbers are available via `resolveLocal` and
  `listArenas`. Relations may carry a kind in their value's `$type` or
  `kind` field. Assembly inspection shows link-bearing fields as roles and
  decodes the fields of assembly claims.
- `inspectCasRecord` identifies recognized DRISL records and reports their
  fields, links, and decode profile. `readGitRepoProjection` reads paged refs
  and object indexes. Use an object's `rawCid` with `Cas.get` to read its
  stored bytes. `readSqliteGraph` reads linked Prolly entries from callgraph
  and taskgraph records, with a default entry limit of 256.
- A map or snapshot operation fetches at most 4,096 blocks. `verify` also
  accepts a lower node budget. Git projection reads are capped at 4,096
  pages per index and 32 levels below the root. Supply entry limits when
  browsing large collections.

## Sandboxes and tasks

The records that name a sandbox, or a task that runs in a sandbox of its
own, are plain objects with `{ "/": "<cid>" }` links.

```js
const run = newTaskRoot(specCid); // Keep it to retry this run.
const { cid, bytes } = encodeTaskRecord("task", run);
const state = new TaskLifecycle(cid);
try {
  if (state.admit("ready")) {
    const expiresAt = "2026-01-31T00:00:00Z";
    state.apply({ kind: "requested", root: { "/": cid }, state: "ready", expiresAt });
  }
  state.state; // "queued"
} finally {
  state.free();
}
```

- `encodeTaskRecord` and `decodeTaskRecord` check every field of the kind of
  record you name. The bytes and CIDs are those of the Rust library.
- `taskSandboxRoot` gives the root of a task's own sandbox. `newSandboxRoot`
  names a standalone one.
- `TaskLifecycle` computes the state from events in order. It throws a
  `"conflict"` error for a request or event the state does not allow.
- `parseTaskView` checks a JSON view and rejects positions outside the
  JavaScript safe integer range. Use the event index's position and link
  for streaming.
- Authorize access before using a CID.

## Measuring a Stream

After initializing the package, feed `Uint8Array` chunks to the accumulator
and call `finish()` after the last chunk. It does not read, cancel or close
the source. The result describes the bytes fed to it, not proof that they
match a claim.

```js
const digest = new DigestAccumulator("both", 1024);
try {
  digest.update(new TextEncoder().encode("hello"));
  const { len, sha256, blake3, rawBlake3 } = digest.finish();
} finally {
  digest.free();
}
```

The second argument is an inclusive byte limit. An update that would exceed
it throws an `"io"` error before hashing any of that chunk and closes the
accumulator; later calls to `update` or `finish` throw `"invalid"`. With one
algorithm selected, the other digest is `null`, and `rawBlake3` is `null`
when BLAKE3 was not requested.

## Limits

- Lengths and sizes are whole numbers from 0 to 2^53 - 1, the largest that
  JavaScript numbers hold exactly. Other numbers are invalid.
- `parseCid` and `formatCid` take CIDs with digests of up to 64 bytes, such
  as SHA-512. `Cas` methods reject a digest over 32 bytes as invalid.
- `Cas` stores raw BLAKE3 CIDs. Reads find a block by a BLAKE3 CID of any
  codec with a 32-byte digest, and nothing for another hash. `putFrom` takes
  a BLAKE3 CID of any codec with a 32-byte digest, as the Python binding's
  `put_from` does, and returns the raw BLAKE3 CID.
- `Verifier` takes CIDs of any codec whose hash is BLAKE3 or SHA-256, with a
  32-byte digest.
- The binding holds about one chunk of a stream at a time, so memory does
  not grow with the length of a block. `put`, `get` and `blake3Cid` hold the
  whole value.

## Errors

The binding throws, or rejects with, an `Error` whose `code` and `name` say
what it is about. Match on `code`; messages may change.

| `code` | `name` | When |
| --- | --- | --- |
| `"invalid"` | `InvalidError` | An argument is malformed: CID text, a length, a prefix, a locked body |
| `"integrity"` | `IntegrityError` | Bytes do not match their CID |
| `"unsupported"` | `UnsupportedError` | The CID's hash or digest length is not supported |
| `"store"` | `StoreError` | The host storage threw, or gave an answer of the wrong type or size |
| `"io"` | `IoError` | A body errored, had too few or too many bytes, or a chunk that is not a `Uint8Array` |
| `"conflict"` | `ConflictError` | A `TaskLifecycle` does not allow the request or event in its current state |

Where the host or a body threw, the error's `cause` is the value it threw.
A `getStream` body that fails its check errors with `"integrity"` (another
digest) or `"io"` (another length), and one whose host stream errors with
`"store"`.

## Example

A host storage over a Cloudflare R2 bucket, which creates objects only if
absent:

```js
import init, { Cas } from "@hiloopai/covalence-js";
import wasm from "@hiloopai/covalence-js/covalence_js_bg.wasm";

const r2 = (bucket) => ({
  async get(key) {
    const object = await bucket.get(key);
    return object && new Uint8Array(await object.arrayBuffer());
  },
  async size(key) {
    return (await bucket.head(key))?.size ?? null;
  },
  async putNew(key, value) {
    const only = { onlyIf: { etagDoesNotMatch: "*" } };
    return (await bucket.put(key, value, only)) !== null;
  },
  async putNewFrom(key, body, length) {
    const sized = body.pipeThrough(new FixedLengthStream(length));
    const only = { onlyIf: { etagDoesNotMatch: "*" } };
    return (await bucket.put(key, sized, only)) !== null;
  },
  async getStream(key) {
    const object = await bucket.get(key);
    return object && { size: object.size, body: object.body };
  },
});

await init({ module_or_path: wasm });
const cas = new Cas(r2(env.BUCKET), "cas");
try {
  const cid = await cas.putFrom(expectedCid, request.body, contentLength);
  const found = await cas.getStream(cid);
} finally {
  cas.free();
}
```

## Build

The package is not on npm yet. Each [GitHub release] attaches it as
`hiloopai-covalence-js-<version>.tgz`, which `npm install` accepts as a
file or URL. Commit-pinned `js-<sha>` prereleases also carry the package and
a `SHA256SUMS` file. Build it from a checkout with `glu build`, which writes it to
`target/glu/js`, or by hand:

```sh
cargo build --locked --release -p covalence-js --target wasm32-unknown-unknown
wasm-bindgen --target web --out-dir target/js \
  target/wasm32-unknown-unknown/release/covalence_js.wasm
cp crates/js/package.json crates/js/src/wasm.js crates/js/src/wasm.d.ts target/js/
```

The `wasm-bindgen` command-line tool must be the version of the
`wasm-bindgen` crate in `Cargo.lock` (`glu` installs that version under
`target/glu/tools`). The generated JavaScript and WebAssembly are build
output under `target/`, not committed.

[GitHub release]: https://github.com/hiloopai/covalence/releases
