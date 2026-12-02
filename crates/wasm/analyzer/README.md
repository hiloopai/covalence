# WebAssembly analyzers

Run a pinned WebAssembly module with bounded fuel, guest memory and output.
A fresh store isolates each invocation. A shared engine reuses pre-linked
modules and a process-local cache tracks native artifacts compiled by that
engine.

A [CID](https://dasl.ing/cid.html) (content identifier) names immutable bytes
in a CAS (content-addressed store). Analysis witnesses are [DASL](https://dasl.ing/)
(Data-Addressed Structures and Links) values encoded in
[DRISL](https://dasl.ing/drisl.html), its deterministic binary format.
A witness links the module, input, additional blobs and output.

Core guests import `input_len`, `input_read`, `blob_open`, `blob_len`,
`blob_read` and `emit_output` from `covalence_cas`. The optional
`component-model` feature exposes the `covalence:cas@0.1.0` resource
adapter. Verified identity blocks share their backing buffer with the host
handle. Larger resources require a trusted chunk layout.

The memo index stores witnesses and their linked request and output blocks.
A caller reopening a memo index must trust the published root. A cold lookup
checks the linked bytes and execution budgets. Cold verification checks data
integrity and does not replay the guest.

Run the release benchmark with
`cargo run --release --locked -p covalence-wasm-analyzer --bin e5-bench`.
