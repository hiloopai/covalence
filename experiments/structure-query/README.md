# Proof-only Prolly queries

Replay a byte-key lookup or an ordered range against a previously validated Covalence Prolly root. The caller obtains the answer computed by the pinned WebAssembly export. The only content available to each new instance is the request and its supplied proof blocks.

A content identifier (CID) binds a codec and hash to bytes. The request and result use DRISL, the canonical encoding of values in the Data-Addressed Structures and Links (DASL) specification. This experiment targets the workspace's DRISL/BLAKE3 Prolly nodes. [CID](https://dasl.ing/cid.html) · [DRISL](https://dasl.ing/drisl.html) · [DASL](https://dasl.ing/) · [Prolly node checks](../../crates/cas/prolly/src/io.rs)

## Export contract

The reference module is a core WebAssembly module for `wasm32-unknown-unknown`. Its raw/SHA-256 CID is `bafkreigmgugnxuqorl5wwdxuayuxdz5o274yhm2cwlyksaihurhamauasi`. The host checks those bytes before compilation. Every instance has zero imports, one memory and a fresh proof store. The verifier retains the compiled code and locally admitted root CIDs between calls.

| Export | Input | Completed result |
| --- | --- | --- |
| `valid` | Binary DRISL/BLAKE3 root CID and its complete node closure | The root CID, after `Map::verify` traverses the tree |
| `query` | Canonical DRISL list `["get", link(root), bytes(key)]` and its proof | Empty list for exact absence, otherwise one `[bytes(key), value]` pair |
| `query` | Canonical DRISL list `["range", link(root), bytes(start), bytes(end)]` and its proof | Every `[bytes(key), value]` pair in bytewise order with `start <= key < end` |

The range requires `start <= end`. Equal bounds give an empty list. A present null value has a row. The export requires byte-for-byte canonical DRISL, including the linked root. [Lookup and range implementations](../../crates/cas/prolly/src/lib.rs)

Root validity requires correctly named and decoded nodes, strictly ordered keys, non-overlapping child key intervals, correct first keys and counts, consistent height and the profile's chunk-boundary checks. Full validation checks each child even when a later query will visit one path. The peer supplies blocks to `Verifier.admit`, which establishes validity by running `valid` locally. The verifier records a CID only when that run completes. [Node decoder](../../crates/cas/prolly/src/node.rs) · [Full verification](../../crates/cas/prolly/src/lib.rs)

Every supplied block is hashed on entry and must match its exact DRISL/BLAKE3 CID. The guest runs the same Prolly traversal as the native path. Looking up a missing block stops replay. The verifier returns the encoded rows only when the export has finished, the host has obtained its complete output, and the root it reports from the decoded arguments is in the verifier's admitted set. There is no claimed answer in this API. A caller comparing a served answer can compare its bytes to the returned value. [Verifier](verifier.py) · [Guest](guest/src/lib.rs)

## Limits and outcomes

| Limit per invocation | Maximum |
| --- | ---: |
| Canonical request | 4,096 bytes |
| Supplied blocks, including unused blocks | 4,096 |
| Entire framed input, including CID and length fields | 4 MiB |
| Encoded answer | 1 MiB |
| Guest linear memory | 64 MiB |
| Wasmtime instruction fuel | 100,000,000 by default, configurable up to 1,000,000,000 |

The guest wire frame contains a little-endian `u32` argument length, the argument bytes, then zero or more blocks. Each block consists of its 36-byte binary CID, a little-endian `u32` byte length and the body. The `input` export supplies the address for this bounded frame. Status zero from `valid` or `query` makes the output available through `output` and `output_len`. A query's wire output starts with the 36-byte root CID and ends with its canonical DRISL answer. The verifier strips the CID after checking admission.

- `InvalidRoot` indicates a root or node violating the validity contract. `RootNotAdmitted` reports that a successful traversal used a CID without a completed local validity check.
- `IncompleteProof` reports a missing required block. `Corrupt` reports a failed block-name check, including on unused supplied blocks.
- `GasExhausted` wraps Wasmtime's typed out-of-fuel trap. `BudgetExceeded` covers framing limits, invalid fuel allowances and oversize encoded answers. Other runtime traps abort the call with `ReplayError`.
- `ModuleMismatch` and `InvalidRequest` reject a changed reference module and a malformed request respectively. Every failure ends verification without returning rows.

## Reproduce

Use the checkout's Rust toolchain, a Python virtual environment, and a fresh fixture directory. Run from the repository root.

```sh
q=experiments/structure-query
rustup target add wasm32-unknown-unknown
"$q/build.sh"
python -m pip install -r "$q/requirements.txt"
cargo build --locked --release -p covalence-cas-prolly --example structure_query
native=target/release/examples/structure_query
wasm="$q/guest/target/wasm32-unknown-unknown/release/covalence_structure_query_export.wasm"
fixture=$(mktemp -d)
"$native" "$fixture" 1
python "$q/test_verifier.py" "$fixture"
python "$q/measure.py" --native "$native" --wasm "$wasm" --trials 25
```

The native executable also accepts `serve REQUEST BLOCKS NEW_OUTPUT`. It checks the supplied root against the block directory, writes the answer, and records the blocks read by the query under `NEW_OUTPUT/proof/`. The measurement script times the full walk, block walk, native answer and verified replay separately. [Native caller and oracle](../../crates/cas/prolly/examples/structure_query.rs) · [Measurement script](measure.py)
