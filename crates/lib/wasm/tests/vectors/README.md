# Core v1 conformance vectors

Read `core-v1.jsonl` as UTF-8, one JSON object per line. Use `name` as the
test ID. Read `module` relative to this directory as binary. Start each row
with a new runtime. Decode `input` (empty if absent) and `output` as hex.
Expect either those exact output bytes or the stable kind in `error`.

- Use default limits unless a field named for a limit overrides it.
- Use 10 billion fuel unless `fuel` is present. Start `cpu_ms`, `deadline_ms`
  and `cancel_ms` at invocation. Zero cancellation means already cancelled.
- `repeat` and `parallel` count calls to the same compiled module. Check
  every result. Run `then` on that module after the first outcome.
- `action` selects an additional check. For `hit`, compile twice.
  For `evict`, fit either image alone, compile the module, `other` and
  the module again, check three misses and run the first handle.
  For `mismatch`, warm the cache and verify `other` against the original CID.
  For `incompatible`, lower the output limit by one before loading a
  precompiled artifact. For `artifact`, load it with the same profile.
- `trace` requires a successful compile span and a run span with that
  outcome. Check payload and CID redaction, including on traps.

Run `cargo test -p covalence-lib-wasm --features native` to replay.
After editing a WAT source, rebuild the checked-in binaries with
`cargo test -p covalence-lib-wasm --test fixtures regenerate -- --ignored`.
The invalid version uses WAT's binary form to preserve the malformed header.
