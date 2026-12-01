# Covalence Rust proof components

This disposable Rust guest drives the generic Covalence kernel host. Its component
CID identifies executable bytes; its returned proof CID identifies the checked
certificate. Running successfully is not itself theorem evidence.

Build and test in the development shell:

```sh
rustup toolchain install 1.98.1 --profile minimal --target wasm32-wasip2,wasm32-unknown-unknown
python3 scripts/proofs/build.py --output target/glu/methane/swap.wasm
cargo test --locked -p covalence-wasm-runtime --test components
```

An empty argument runs `All[p,q] ⊢ All[q,p]`. Natural-number modes use the
shared, untrusted `covalence-math-nat` library to install closed lambda/recursor
definitions through `host.define`, then submit certificates through `host.infer`:

| Argument | Exact theorem, with no assumptions |
| --- | --- |
| `nat-add` | `3 + 4 = 7` |
| `nat-add-zero` | `∀ n : Nat, n + 0 = n` |
| `nat-mul-zero` | `∀ n : Nat, n × 0 = 0` |
| `nat-pow-zero` | `∀ n : Nat, n⁰ = 1` |

The three universal proofs run the same Rust procedure as native callers:

```rust
let naturals = NatDefinitions::install(covalence::kernel::host::define)?;
let proof = naturals.prove_add_zero(covalence::kernel::host::infer)?;
```

Each procedure first proves an equality with the free variable `n`, then uses
universal introduction to bind it. It supplies no assumption certificate. The
runtime tests compare native and guest proof CIDs and the complete sequents,
replay transferred certificate blocks in an empty session, and reject an
expected sequent with a different LHS even when the conclusion matches.

Literals use canonical arbitrary-precision unsigned bytes. Arithmetic names
carry no authority; the kernel authenticates definition blocks and checks their
closed bodies/types. The chosen recursor definition sets `n⁰ = 1` for every
natural `n`, including zero.

The WIT package is `covalence:kernel@0.1.0`, with imported `host` operations
`intern`, `define`, `infer` and exported `proof.run`. Its world is `component`.
`covalence-wasm-runtime::run_component` executes these bytes, rechecks the returned
certificate, and compares the full expected sequent when supplied. Fuel and memory
limits bound execution. Guest errors/traps cannot produce receipts and preserve
prior checked session state. The guest's development profile uses `opt-level = 1`
so its JSON builders fit that fuel budget while retaining debug information and
development assertions.

The guest is a separate Cargo workspace. `build.py` keeps its Rust source,
lockfile, WIT, embedded bundle and the shared SDK crates in the output
directory's `source/` folder.
The same script accepts `--bundle path/to/bundle.json` and `--release`.
`build_export` collects the checked certificate's mathematical dependencies,
compiles this template and validates the result in a fresh session. Metadata is
retained in authenticated blocks; metadata-only links are not proof dependencies.

The fixture accepts `trap` and `return:<CID>` for authority tests. Components
currently execute in native Wasmtime. The browser generates component bytes
through the Rust/WASM JS emitter; browser component execution is a separate step.
