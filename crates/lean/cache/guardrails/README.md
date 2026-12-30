# Lake cache baseline

Run from the workspace root with the Rust toolchain in `rust-toolchain.toml`.
The [Lake CI job](../../../../.github/workflows/ci-lake.yml) pins both Lean
nightlies, the archive codec and the Lake overlays. Use the matching Lean
`bin` on `PATH`, install its codec and unpack the overlay beside the release
binary as in that job. Use a disposable toolchain: the CLI installs the overlay.

## Checks on pull requests

```sh
python3 -I -B crates/lean/cache/guardrails/check.py
export LAKE_TEST_TOOLCHAIN=leanprover/lean4:nightly-2026-11-05
cargo test --locked --release -p covalence-lean-cache --features lake-tests \
  --test lake workloads::exact_object_traffic -- --exact
```

The strict all-target Clippy check still runs separately. The additional
check uses [clippy.toml](clippy.toml) only for the Lake library, not tests or
unrelated crates. Both library and binary deny missing documentation.
The longest function is 241 lines by Clippy's count. Lower the limit toward
100 as functions split. [Per-file budgets](baseline.csv) start at zero for
new files. Lower them when removing sites; do not transfer them between files.

- 10 unwraps, 59 stdout and 20 stderr diagnostics.
- 9 disallowed type diagnostics for `Condvar` (including imports) and 48
  disallowed method diagnostics: 9 `available_parallelism`, 6
  `persist_noclobber` and 33 `env::var_os`.

The [traffic test](../tests/support/workloads.rs) runs the real CLI on a
three-module project against a loopback S3 server. It fixes Git commit times
and uses a fixed forwarding script for the archive codec in a private
installation: the executable digest affects compressed snapshot sizes. It
omits the optional `build.json` before each publication to exercise revision
maps independently of variable compressed build manifests. The seed run
also leaves an untracked file so it cannot take the exact-tree shortcut.
The edit changes one leaf and rebuilds its importer.

Each command starts a fresh count. Include misses, ranges and conditional
attempts. Bytes are successful GET payloads and attempted PUT bodies from
`Content-Length`, not HEAD metadata, HTTP headers or error documents.
The two columns give **GET / HEAD / PUT · download / upload** in bytes.

| Command | 2026-10-30 | 2026-11-05 |
|---|---|---|
| Build | 4/0/0 · 0/0 | 4/0/0 · 0/0 |
| Cold put with seed | 6/36/59 · 0/36918 | 6/36/59 · 0/36987 |
| Warm put with seed | 7/1/1 · 2351/60 | 7/1/1 · 2349/60 |
| Cold get | 25/0/0 · 12513/0 | 25/0/0 · 12534/0 |
| Warm get | 3/0/0 · 120/0 | 3/0/0 · 120/0 |
| Targeted seed | 25/0/0 · 16963/0 | 25/0/0 · 16989/0 |
| No-op build | 2/0/0 · 60/0 | 2/0/0 · 60/0 |
| Edit build | 3/0/0 · 0/0 | 3/0/0 · 0/0 |
| Edit put with seed | 10/22/38 · 2317/26293 | 10/23/37 · 2317/26209 |
| Edit get | 4/0/0 · 180/0 | 4/0/0 · 180/0 |

## CLI study (not a timing check)

Use Linux and GNU time at `/usr/bin/time`. Run once per sample; set
`LAKE_BENCH_EXTRA=63` for 66 modules, or adjust the number of additional
leaf modules to study a larger project.

```sh
LAKE_BENCH_EXTRA=0 cargo test --locked --release -p covalence-lean-cache \
  --features lake-tests --test lake workloads::measure_cli \
  -- --ignored --exact --nocapture
```

The `lake,` CSV rows cover a fresh directory pool and a fresh loopback S3
pool with 10 ms added per request. Directory runs have no HTTP traffic.
Unlike the count test, the study keeps the full build manifests. Wall time
covers the wrapped command including subprocesses, not fixture preparation
or Cargo. Peak RSS is GNU time's maximum resident set size in KiB, not the
sum of concurrent processes. Neither measure includes the server's memory.

For a change, alternate base and candidate on the same quiet machine with
identical toolchains and module counts. Compare per-command medians, retain
raw samples and repeat if noise obscures the 3% limit. Use a representative
project to qualify an optimization; these synthetic cases are not a
production throughput estimate.

### Reference run

Linux x86-64, 12 CPUs available to the study, Rust 1.98.1 release build,
Lean nightly 2026-11-05 with the pinned overlay and codec. Cache source:
`00e77b61` plus the targeted seed change `46f30f41`. Each cell is the
median **wall ms / peak MiB** of three runs. Workspace tests shared the
host on separate CPUs. Wall-time spread exceeded 3%; rerun the base
alongside the candidate rather than treating these times as absolute limits.

| Command | 3 directory | 3 S3 | 66 directory | 66 S3 |
|---|---:|---:|---:|---:|
| build | 1793.0 / 259.4 | 1269.2 / 259.4 | 5360.6 / 259.8 | 5313.7 / 259.8 |
| cold-put | 763.7 / 103.0 | 1207.6 / 113.9 | 764.5 / 103.3 | 1720.1 / 130.8 |
| warm-put | 666.4 / 94.6 | 1028.6 / 94.6 | 543.7 / 94.4 | 918.9 / 96.0 |
| cold-get | 487.8 / 94.4 | 667.5 / 94.6 | 489.4 / 94.5 | 1134.1 / 94.6 |
| warm-get | 433.3 / 94.1 | 375.4 / 94.5 | 322.4 / 94.4 | 415.5 / 94.6 |
| targeted-seed | 593.6 / 99.7 | 814.8 / 98.1 | 550.0 / 126.8 | 894.5 / 126.8 |
| noop-build | 741.8 / 98.0 | 745.4 / 98.1 | 648.2 / 124.7 | 811.4 / 124.6 |
| edit-build | 1356.2 / 255.8 | 1169.8 / 257.6 | 1128.2 / 257.9 | 1321.6 / 257.6 |
| edit-put | 620.9 / 94.6 | 1254.3 / 111.3 | 659.5 / 94.6 | 1297.7 / 107.6 |
| edit-get | 392.1 / 94.7 | 572.0 / 94.5 | 402.8 / 94.7 | 520.8 / 94.7 |
