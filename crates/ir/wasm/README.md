# Component IR prototype

`covalence-ir-wasm` emits component bytes directly from a small
serializable program. It uses `wasm-encoder` for the core module and
`wit-component` to connect and validate its WIT interface. It invokes no compiler,
linker process or external tool while generating a component.

The temporary API is:

```rust
let bytes = covalence_ir_wasm::emit(&program)?;
```

`Program` carries the WIT source/world, an imported interface and function names,
one export name, ordered `Call` records and an `Outcome`. Each call contains a
static input string and an optional expected output string. Host errors propagate;
an unexpected successful string becomes a guest error. The outcome returns a
static string, returns an error or traps.

The intended WIT shape for every imported function and the export is
`func(string) -> result<string, string>`. The encoder validates canonical ABI
compatibility; the caller supplies the logical WIT types. The Covalence proof adapter uses one fixed
world and typed host bindings. The exported argument is ignored.
The guest has a wasm32 memory and canonical ABI allocator, limited to 64 MiB.
Its allocator retains allocations for the lifetime of this disposable instance.
There are no loops or branches in the public IR, dynamic arguments, resources,
implicit WASI imports or general-purpose Wasm instruction API yet.

This crate has no proof or kernel semantics. Its string checks only enforce the
program's requested call sequence. The host decides which capabilities to grant
and whether the returned value has any mathematical meaning.
