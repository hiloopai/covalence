# Benchmarking

Covalence benchmarks use [Criterion](https://criterion-rs.github.io/book/) in
Rust and [pytest-benchmark](https://pytest-benchmark.readthedocs.io/) in
Python. Both also count what an operation asks of its content-addressed store
(CAS). One command runs them all:

```sh
glu bench
```

It prints a table and writes `target/glu/bench/bmf.json`, in version 1 of the
[Bencher Metric Format](https://bencher.dev/docs/reference/bencher-metric-format/)
(BMF). Criterion's results and `pytest.json` are beside it.

## Measures

Each benchmark is named `suite/operation/shape`. An iteration can replay a
whole trace; results are for one logical operation.

| Measure | Meaning |
| --- | --- |
| `latency` | Nanoseconds for one operation, from the median sample |
| `throughput` | Operations a second, from the same sample |
| `calls-per-op` | Calls to the store for one operation. A batch is one call |
| `read-amplification` | Bytes read from the store, divided by the payload |
| `write-amplification` | Bytes written to the store, divided by the payload |

- The payload is the bytes that the caller asked to move. Each benchmark says
  what it counts, if that is not plain.
- The bounds of a time are Criterion's 95% confidence interval, or
  pytest-benchmark's quartiles. Do not compare one kind with the other.
- Counts come from one untimed run and are exact. They do not cover disk
  traffic, or work inside the counted store.
- A benchmark that uses no store reports only times.

## Shapes

Use these four workloads for anything that reads or writes blobs. Each
stresses a different cost:

| Shape | Blob | Reads | Shows |
| --- | --- | --- | --- |
| `tiny` | 128 bytes | 1,000 whole | The fixed cost of a call |
| `random` | 2 MiB | 20 ranges of 64 KiB | Work repeated for each request (N+1) |
| `fat` | 16 MiB | 1 whole | The cost of a byte |
| `cache` | 1 MiB | 1 range of 4 KiB | What a miss costs, and a hit saves |

Measure reads `cold`, on new state each time, and `warm`, on state that an
earlier run has used. Other data can have its own shape, named for its fixture.

`Shape` in [`covalence-cas-bench`](../crates/cas/bench/src/shape.rs) and in the
[Python harness](../crates/python/benchmarks/harness.py) define the same four.
Change both together. The two languages generate different pseudorandom bytes
and offsets.

## Add a Rust benchmark

Write a Criterion benchmark with `Suite` from `covalence-cas-bench`. Its crate
documentation has a complete example, and
[`shapes.rs`](../crates/cas/oci-serve/benches/shapes.rs) measures all four
shapes. Declare it in `Cargo.toml`:

```toml
[[bench]]
name = "shapes"
harness = false
test = true
```

`test = true` makes `cargo test` run each case once, without timing it, and
makes `glu bench` find it. A test in `tools/glu` checks for it. While you work,
run one benchmark with Criterion's own options:

```sh
cargo bench -p covalence-cas-oci-serve --bench shapes -- read_cold
```

## Add a Python benchmark

Add a test to [`crates/python/benchmarks`](../crates/python/benchmarks) that
calls `measure.cold` or `measure.warm`. Each test is one case. `glu test` runs
each one once, without timing it. To time them, install a release wheel and
[the test requirements](../crates/python/requirements-test.txt), then run:

```sh
python -I -m pytest -c crates/python/pyproject.toml crates/python/benchmarks -k random
```

## Studies

A program that explores settings, a remote store or contention can keep its
own options and output. Examples are
[`policies.rs`](../crates/sqlite/cas/benches/policies.rs),
[`refs_bench.rs`](../crates/cas/refs/examples/refs_bench.rs) and
[`async_cas.py`](../crates/python/benchmarks/async_cas.py). `glu bench` leaves
them out. Put new Rust ones in `examples/`, and add a benchmark here for any result
that should be tracked.

## Guard against regressions

- Bound exact counts in ordinary tests, as
  [`amplification.rs`](../crates/cas/bench/tests/amplification.rs) does. They
  do not depend on the machine.
- Do not assert times in tests. Compare them on one quiet machine.
- The Benchmarks workflow runs `glu bench` on request and keeps the report. No
  check depends on its times.

To keep a history, send the report to [Bencher](https://bencher.dev), which
you can host yourself. This fails if any benchmark makes more calls than
before:

```sh
bencher run --project my-project --adapter json_v1 --file target/glu/bench/bmf.json \
  --threshold-measure calls-per-op --threshold-metric value \
  --threshold-test percentage --threshold-max-sample-size 2 \
  --threshold-upper-boundary 0 --thresholds-reset --error-on-alert
```

[github-action-benchmark](https://github.com/benchmark-action/github-action-benchmark)
reads `pytest.json` with `tool: pytest`. It keeps only the Python times, for
whole iterations.
