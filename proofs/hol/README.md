# Rust-authored multi-theorem HOL component

`glu build` builds `target/glu/hol/hol.wasm` from this template. Standalone:

```sh
python3 scripts/proofs/build.py --hol --output target/glu/hol/hol.wasm
```

The retained `source/` folder includes the locked, relocatable userspace SDK.
`proof.run-many` invokes the same `covalence-math-hol::run_library` procedure as
native Rust. It returns 17 stable theorem names and claimed certificate CIDs;
the host replays them all and creates a checked index. The `propositional`
argument returns the four propositional examples. `proof.run` proves the first
HOL result, identity, directly under the smaller single-proof execution budget;
it accepts an empty argument or `identity`. Other library modes use `run-many`.
See [completed rules and mathematical
limits](../../crates/math/hol/README.md) and [host result checks](../../crates/wasm/runtime/README.md).

Authority regression arguments `duplicate`, `malformed`, `return:CID` and
`append:CID` deliberately forge result lists; the host must reject them.
Compiled bytes and generated source copies are build artifacts, not source
identities or theorem authority.

[`theorems.json`](theorems.json) is the pinned source table of all 17 library
results. Each name records a `proof` certificate CID and a separate `judgment`
CID for its complete sequent, including assumptions. The table itself addresses
ordinary canonical DASL data; labels, judgment blocks and a matching table hash
grant no theorem authority. The native/WASM regression derives every certificate,
replays all results, and checks both the table CID and each pinned address. To use
a saved table, authenticate its blocks and replay every proof with
`replay_named_index`; missing data or failed inference does not expose checked
results. Changes to the library's term or binder spelling must update the pinned
table deliberately and pass those derivation/replay checks.

To save the authenticated expected name index for review or a later run:

```sh
cargo run --offline -p covalence-wasm-runtime --example hol_index > hol-theorems.json
```

This writes ordinary canonical DASL debugging data. A later consumer must use
`replay_named_index` with all certificate dependencies; the file cannot grant
truth through names or addresses.

The `lists` multi-proof mode invokes the reusable
[`covalence-math-list`](../../crates/math/list/README.md) library. Its eighteen
exports are assumption-free universal list laws and Nat addition monoid
prerequisites; [`crates/math/list/theorems.json`](../../crates/math/list/theorems.json)
pins their certificate and full-judgment addresses. Native and WASM execution
produce identical entries and index, including fresh authenticated replay.
The Lists profile uses one billion execution fuel; the smaller HOL example
profile exhausts while deriving the Nat basis. Memory/ABI/replay limits still
apply. Empty/`hol`, `propositional` and `lists` select supported libraries;
unknown modes fail instead of silently selecting a fixture. The existing
negative-test modes still exercise forged/duplicate/malformed returned entries.
