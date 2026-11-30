# Micro-WASM and Salsa

This standalone prototype runs pinned core WebAssembly analyzers against a
content-addressed store (CAS). A [content identifier (CID)](https://dasl.ing/cid.html)
binds a codec and digest to bytes. Structured records use the
[DRISL](https://dasl.ing/drisl.html) encoding of
[Data-Addressed Structures and Links (DASL)](https://dasl.ing/).

## Run

From the repository root, using its Rust toolchain:

```sh
manifest=prototypes/micro-wasm-salsa/Cargo.toml
cargo test --locked --manifest-path "$manifest"
cargo run --release --locked --manifest-path "$manifest" -- bench
```

This crate is its own Cargo workspace. Tests compile the checked-in WAT
(WebAssembly text) to core Wasm with `wat` and store raw BLAKE3 blocks. The
bench reports nearest-rank p50, p95 and p99, with throughput calculated as
samples divided by total measured time. It uses a local in-memory CAS, one
thread and ten discarded warm-up samples per operation.

- Cold compile times `Module::new` with a preexisting engine and Wasm bytes.
  AOT timings include canonical key lookup, checked CAS read and deserialization.
- On-demand and pooled cases both use warm linked templates, then create a
  fresh store, read the pinned input, instantiate, call and hash the output.
  Compare the pooled cases with the sub-millisecond execution target. The
  measurements include ABI calls and output construction.
- The fresh-database sample includes database, memo-index and input-handle
  creation. It reads and verifies the CAS record closure on each sample.
- The tree cases time the query with a warm engine and a prebuilt Prolly tree.
  The first query starts with empty Salsa and CAS memo indexes. The edit
  retains the 64 input handles, replaces one CID, and starts timing after
  updating both the Prolly root and the Salsa input. The runner checks that
  the execution count goes from 64 to 65.

## Guest contract

The engine consumes Wasmtime instruction fuel, canonicalizes floating-point
NaN arithmetic and disables relaxed SIMD, threads, multiple memories,
memory64 and custom page sizes. It links only these core Wasm imports
from `covalence_cas`. Guests export `run: () -> ()` and expose a linear
memory as `memory` for byte transfers.

| Function | Contract |
| --- | --- |
| `input_len() -> i32` | Return the size of the verified primary input. |
| `input_read(offset, dst, len) -> i32` | Copy exactly `len` bytes from input at `offset` into memory at `dst` and return `len`. |
| `blob_open(cid_ptr, cid_len) -> i32` | Verify a binary or UTF-8 textual CID and return an invocation-local positive handle. Reopening a CID returns its existing handle. |
| `blob_len(handle) -> i32` | Return a verified secondary blob’s size. |
| `blob_read(handle, offset, dst, len) -> i32` | Copy exactly `len` bytes from the blob into guest memory and return `len`. |
| `emit_output(src, len) -> i32` | Copy bounded output bytes and return `len`. The last successful call supplies the result. |

All parameters are `i32`. Invalid arguments return `-1`. A failed CAS
open returns `-2` for missing, `-3` for corrupt and `-4` for storage
failure. The first such CAS failure determines the run outcome, including
when the guest ignores the status or traps. An oversized output also
fails the run. An execution that completes without output is a trap.

`PoolConfig` sets the number of instance, memory and table slots and their
maximum sizes. A per-invocation `FuelProfile` sets the instruction, memory,
table and output ceilings. A fresh store isolates guest memory and state
between calls, including after traps. One memory and one table are supported
per guest. The guest provides the canonical output encoding. The proof example
checks syntax, counts tokens and reports depth in a nine-byte verdict. The
multi-blob example emits a four-byte FNV-1a checksum. Both byte formats use
little-endian integers.

## Cache boundaries

- **Native artifacts.** The DRISL/BLAKE3 AOT key binds the Wasm CID,
  Wasmtime version, target architecture and engine compatibility fingerprint,
  and a CID of the fuel profile. A private process-local mapping points to
  Wasmtime-produced `.cwasm` files stored as raw CAS blocks. A fresh engine
  can share that mapping and reload checked artifacts from the same CAS.
  A CID proves byte identity. Authority to deserialize native code comes
  from the private mapping populated by local compilation. A fresh process
  builds a new mapping. A warm template pins the compiled module and links
  for one module CID. Store limits and fuel are set afresh per invocation.
- **Durable results.** `MemoIndex` maps the DRISL/BLAKE3 CID of
  `[module link, input link, profile]` to a `vc.cov.wasm.memo.v1` block.
  That record binds the key to a `vc.cov.wasm.witness.v1` block. The witness
  binds the module, primary input, first-open order of distinct secondary
  blobs, profile, fuel consumed and output. The profile tuple is
  `[fuel limit, memory bytes, table elements, output bytes]`. Fuel and byte
  counts use eight-byte big-endian byte strings. Table size is a DRISL integer.
  The memo root is a trusted checkpoint managed by the caller. Save it
  after writes and reopen it against the same persistent CAS to reuse results
  across processes. The in-memory benchmark simulates reopening with a new
  database and the same store. A cold lookup checks the index path, canonical
  record and witness, and verifies all named blobs. A CAS integrity error is
  surfaced to the caller. A trusted root authorizes the recorded result;
  verifying its closure establishes integrity of the named bytes.
- **Salsa.** The tracked analyzer query memoizes by stable
  `AnalysisInput` handle. Revising one handle and its tree root preserves
  dependencies for the other handles. The tree walks the Prolly keys in order
  and saves a `vc.cov.wasm.tree.v1` result with the root and ordered rows
  `[key, module link, input link, profile, [status, detail]]`. Failure rows
  retain stable status and relevant missing or corrupt CID. A Salsa hit
  returns its in-process result without CAS I/O. Use a fresh database to
  revalidate the durable closure after storage availability or authority changes.

The prototype assumes the caller scopes the runtime and memo index to the
same store, execution policy and authorization domain. Pin checkpoint roots
as CAS retention roots. Share one `MemoIndex` among in-process writers and
serialize checkpoint publication externally across processes. A process
restart may repeat work if it occurs before the root is published. Wasmtime
fuel meters guest instructions. Host CAS latency, host buffering of verified
blobs, compilation cost and cache growth are outside that fuel budget.

The component and graph boundary is in `HANDOFF-E6.md` in this directory.
