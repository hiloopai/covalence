# Operation spans

One [`tracing`](https://docs.rs/tracing) span for each Covalence operation,
with the same names and attributes in every crate and binding. Without a
subscriber that wants them, a span costs one check of an atomic.

[`operation!`] opens a span with the target [`TARGET`]. [`Operation::run`] and
[`Operation::run_async`] close it with an outcome. Any `tracing` subscriber can
collect them.

```rust
use covalence_lib_telemetry::{Failure, operation};

let blocks = [b"hello"];
let block = operation!("cas.get", "example").run(
    || blocks.first().ok_or("no blocks"),
    |span, block| span.block(Some(block.len() as u64)),
    |_| Failure::Error("missing".into()),
);
assert_eq!(block, Ok(&b"hello"));
```

| Attribute | Meaning |
| --- | --- |
| `covalence.provider` | The store or sandbox provider that was called |
| `covalence.outcome` | `ok`, `error`, or `cancelled` if the caller gave up |
| `error.type` | The kind of error, never its message |
| `covalence.hit` | Whether a read found what it asked for |
| `covalence.bytes` | Payload bytes read or offered for writing |
| `covalence.wasm.fuel` | Instruction fuel consumed by a WebAssembly invocation |
| `covalence.batch.count` | Blocks asked for or written together |
| `covalence.batch.hits`, `covalence.batch.misses` | Blocks found and not found |
| `covalence.sandbox.id` | The sandbox name |
| `covalence.sandbox.health` | What the provider reported |
| `covalence.image` | The image of a launch, if it is a plain reference |
| `covalence.resources.cpu` | CPU limit in cores |
| `covalence.resources.memory` | Memory limit in MiB |
| `covalence.resources.gpu`, `covalence.resources.gpu_model` | Devices and their model |

Failed spans also set `otel.status_code`, which OpenTelemetry layers for
`tracing` turn into the span's status. Spans never hold CIDs, payloads, map
keys, paths, commands, variables or error messages.
