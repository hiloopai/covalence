# Bounded WebAssembly execution

Run an import-free [WebAssembly 1.0](https://www.w3.org/TR/wasm-core-1/)
module with one byte string as input and one as its answer.

The default feature set is empty. Enable `profile` for portable admission
checks or `native` for those checks and the Wasmtime 51.0.0 runtime.
Independent facade features expose `wasmparser`, `wasm-encoder`, `wit-parser`
and `wit-component` at 0.258.3. The separate `wasmtime` feature exposes
the 49.0.1 component engine. Both engines are excluded on wasm32.

## Byte exchange v1

A module must export these names with exactly these types.

| Export | Type | Purpose |
| --- | --- | --- |
| `memory` | 32-bit linear memory | Holds both byte strings |
| `_initialize` (optional) | `() -> ()` | Runs once after instantiation |
| `alloc` | `(i32) -> i32` | Reserves the input length and returns its address |
| `evaluate` | `(i32, i32) -> i64` | Takes address and length, returns `address << 32 \| length` |

All addresses and lengths are unsigned. Even empty buffers need an address
at or before the memory end. Both ranges must fit without wrapping in 32 bits.
The host checks the output limit before copying. Each call gets a fresh store
and instance. Only the copied answer leaves the store.

```rust
# #[cfg(all(feature = "native", not(target_arch = "wasm32")))]
# {
use covalence_lib_wasm::{Budget, Profile, WasmRuntime};

let runtime = WasmRuntime::new(Profile::default(), 8 << 20)?;
let bytes = include_bytes!("tests/vectors/echo.wasm");
let module = runtime.compile_bytes(bytes.as_slice().into())?;
assert_eq!(module.run(b"hello", &Budget::default())?, b"hello");
# }
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Pooled execution

`WasmRuntime::new` allocates on demand. For frequent calls, use
`WasmRuntime::new_pooled(profile, cache_bytes, max_concurrency)`.
All modules in the runtime share the pool. Choose 1 to 1024 slots and
limit concurrent calls to that number. A call returns `Error::Host` if
every slot is busy.

Each slot reserves virtual address space (about 4 GiB for linear memory
on 64-bit hosts). On Linux, Wasmtime can keep up to 128 KiB of reset linear
memory resident per idle slot. Every invocation starts with fresh guest state.
An on-demand compiler can supply artifacts to a pooled runtime with the
same build, compatible CPU and matching profile.

## Identity and limits

A [content identifier (CID)](https://github.com/multiformats/cid)
covers the complete original binary, including custom sections. Pass a
`Fact<Cid<Bdasl>>` with the raw codec to `compile`. Use `compile_verified` to
verify bytes against an expected CID or `compile_bytes` to assign a new
raw BLAKE3 CID. The answer remains untrusted data.

- The cache retains linked templates by CID and engine/profile fingerprint.
  Its weight counts compiled image bytes. Live handles can outlast eviction.
  Use `get_cached(*source.claim())` before reading a stored artifact. A hit
  refreshes recency. On a miss, only the subsequent `load` or `compile`
  counts the miss and emits a span.
- The profile bounds binary size, linear memory, table elements and transfers.
  Wasmtime canonicalizes floating-point NaNs. The module receives no host
  functions, clocks, files or network access.
- Fuel covers start functions and every exported call. Optional thread CPU
  time, wall deadline and cancellation are checked at entry, at Wasmtime epoch
  checks and before returning success. Epochs tick about once a millisecond.
  These checks can overshoot. CPU budgets require a thread CPU clock.
- Compilation runs outside the execution budget. For hard compiler limits,
  call `precompile` in a trusted, resource-limited worker. Keep its entire
  output private and immutable through storage and transport. Only the
  trusted parent may reconstruct an `Artifact` with the unsafe
  `from_trusted_compiler` constructor. `load` checks source and compatibility
  before use. Neither a CID nor a compatibility check proves the provenance
  of executable native code.
