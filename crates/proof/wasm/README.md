# Covalence WASM proof generation

`covalence-proof-wasm` is an **untrusted** proof-component
generator built on the [generic component IR](../../ir/wasm/README.md).
It lowers the existing certificate debugging bundle:

```json
{
  "root": "PROOF_CID",
  "blocks": [
    { "cid": "BLOCK_CID", "json": "BLOCK_DEBUG_JSON", "proof": false },
    { "cid": "PROOF_CID", "json": "INFERENCE_DEBUG_JSON", "proof": true }
  ]
}
```

Those uppercase values are placeholders; use a complete bundle returned by the
kernel session; [the checked conjunction-swap fixture](../../../proofs/methane/bundle.json) is a complete example.
Blocks must appear after their dependencies. A data block becomes
a `kernel.intern` call; a proof block becomes `kernel.infer`. Each returned CID
string must match the bundle, and `run` returns the requested root CID.

Native Rust uses `generate(&Bundle)` or `generate_json(&str)`, returning
`Generated { program, bytes }`. `lower(&Bundle)` exposes the intermediate program
without emitting bytes. The wasm-bindgen browser module exposes:

```javascript
const componentBytes = generate_component(JSON.stringify(bundle));
const program = JSON.parse(proof_ir(JSON.stringify(bundle)));
```

Install the pinned Rustup targets from the development shell:

```sh
rustup toolchain install 1.98.1 --profile minimal --target wasm32-wasip2,wasm32-unknown-unknown
```

Run `glu build` to build the bindings and both proof components. `glu test`
builds the proof components before running the Rust tests. To build the
browser bindings on their own, run:

```sh
python3 scripts/proofs/build_api.py
```

The output is `target/glu/methane/generator-js`; `--out-dir PATH` overrides it.

The build compiles this Rust generator once; the browser loads that WASM module.
Each proof then produces a Wasm component directly in that module, with no
per-proof Rust compilation.

Generation does not prove a theorem or validate the bundle's claimed CIDs. The
existing native `run_component` grants the two kernel imports, runs the emitted
component, replays its returned certificate and compares the **entire expected
judgment**. Returning a data CID, a different left-hand side, a guest error or a
trap cannot produce a matching checked receipt. Components currently execute in
the native host; browser component execution and dynamic tactic loading remain
separate follow-ups.

The narrow IR currently embeds static call inputs, ignores `run`'s argument,
and uses a bounded allocator that retains allocations until the instance ends.
The authority tests execute actual emitted bytes, including fresh replay, host
errors, exact CID mismatches, traps, Unicode and memory growth.
