# A Lake build across disposable workers

[The demo](demo.py) builds one generated Lean import graph, kills a worker,
and finishes from a local [Covalence event index](../../crates/python/tests/test_events.py).
It needs no services, credentials, shared cache or existing Lean project.

## Run

Use Linux, Python 3.11+, the [repository's Rust toolchain](../../README.md#getting-started)
and stock Lean/Lake. From the checkout root:

```sh
# With Elan; or put the matching release's bin directory first on PATH.
export ELAN_TOOLCHAIN=leanprover/lean4:nightly-2026-11-05
elan toolchain install "$ELAN_TOOLCHAIN"
python3 -m venv .venv
. .venv/bin/activate
python -m pip install ./crates/python
python experiments/lake-events/demo.py
python experiments/lake-events/demo.py --bench 8
```

The tested Lean revision is `67dafde474fbaf278d6d7f822068549bf6e532fa`.
The demo relies on this Lake version's artifact layout and `Built` messages.

## What crosses a worker boundary?

`Base` feeds four chains (`A0 → A1 → A2`, and likewise B, C and D).
`Join` imports all four tips. Each middle module defines a value using its
predecessor and proves 128 small arithmetic theorems.

- **lake** builds `+Dag.Join` once in one workspace. Lake can run imports in parallel.
- **module** starts a fresh Lake process and source copy per module (14 jobs).
- **branch** asks Lake to build each chain's tip, so intermediate outputs stay
  local until the chain completes (6 jobs including Base and Join).
- **recover** runs the branch plan but sends `SIGKILL` to the A worker's process
  group after Lake reports building A0. The other branches finish. The demo
  deletes **all** worker directories and reopens the database. Only the missing
  A chain and Join may run. A0 is lost work: the checkpoint is a whole branch.

One coordinator runs up to four Lake processes per wave. It commits new files
under `.lake/build` (including `.olean`, `.trace` and hash sidecars) with
`Cas.sqlite_simple(...).put_many` before appending a completion that links to
those blocks. `EventIndex.append` returns a new immutable root; `SqliteRefs`
publishes it under `done` in the same database. Each wave starts from
`EventIndex.replay`, not a directory scan. The coordinator restores the
transitive inputs of each ready job. Lake resolves imports and validates reuse.

Every trial checks the exact multiset of modules Lake reports building per
successful job, including a single build of Base. Distributed results must
also restore into an empty build tree. All modes must pass `lake --rehash
--no-build build +Dag.Join` and `lake env lean Check.lean`, which imports the
result and proves `answer = 16` by reflexivity.

## Reading the measurements

`--bench N` rotates the starting mode each round and prints individual trials
and per-field medians. Keep the same CPU budget for the whole command. Use a
multiple of four rounds to balance order. No build tree or SQLite database is
reused between trials; the OS page cache can be warm.

- `wall_ms` includes copying sources, starting processes, building, and, for
  distributed runs, opening SQLite, moving outputs, publishing and final replay.
  It excludes fixture generation, the separate verification and final cleanup.
  `cpu_ms` sums user and system time for Python and waited-for children.
- `save_ms` and `restore_ms` include filesystem work and local block transfer.
  `puts`/`gets` count artifact batches, `put_bytes`/`get_bytes` their logical
  bytes, not physical I/O. `append_ms` includes event storage, indexing and
  ref publication; `replay_ms` includes reading the head. These coordinator
  times can overlap compilation; don't add them to wall time.
- `resume_ms` starts **after** the surviving jobs finish and the workspaces
  are deleted. `wall_ms` for recovery includes both phases and deletion.

This is a trusted, fixed graph with one writer and a temporary database per
trial, not a general scheduler. The test covers worker loss, not power loss,
concurrent coordinators, untrusted inputs or network transfers. No remote cache
or `cov-lake-cache` is involved.
