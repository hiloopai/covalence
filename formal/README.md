# Formal models and the spec-drift rule

The Lean models of the storage, snapshot, ref and Git protocols live in
[`prototypes/cas-provider-laws`](../prototypes/cas-provider-laws),
[`formal/models`](models) and `crates/*/*/formal`. This directory holds the
rule that keeps them current and the checks that enforce it.

## The rule

A pull request that changes modelled behaviour updates the model in the same
pull request, or in a linked companion pull request:

- extend the Lean model and state the invariant;
- prove it, with no `sorry`, or check it in a bounded search and state the
  bounds;
- regenerate the test vectors, and have a Rust or Python test read them;
- add a line to [`SPEC-DELTA.md`](SPEC-DELTA.md) that links the Lean model and
  names the invariant.

A change with identical semantics (a pure performance change, a refactor)
says so in its description and names what covers it:

```text
Formal: no semantic change — CasSnapshot.retry_cannot_advance_twice
```

A change whose model update is in another pull request names it:

```text
Formal: companion hiloopai/covalence#54
```

## What CI checks

| Workflow | Runs | Fails when |
| --- | --- | --- |
| Formal models | [`lean-models.sh`](lean-models.sh) on every pull request | a model does not build with warnings as errors; a theorem depends on `sorry`, `native_decide` or an axiom; a checked-in vector differs from the generator's output; a Lean file is not built by any project; a namespace with theorems is missing from the axiom audit |
| Spec drift | [`spec_drift.py`](spec_drift.py) on every pull request, again when its description is edited | a guarded path changed and the pull request neither changes a model path, nor names an existing theorem or vector file after `Formal: no semantic change —`, nor identifies an open or merged companion whose GitHub PR diff includes a non-removed Lean source in a model directory |

The guarded paths, the model paths and the exemptions are the globs in
[`spec-drift.toml`](spec-drift.toml):

| Area | Guarded paths |
| --- | --- |
| storage | `crates/cas/{checked,kv,memory,sqlite,trait,set,rosetta}/src/**`, `crates/cas/sqlite/examples/**`, `crates/kv/*/src/**`, `crates/blob/*/src/**`, `crates/lib/sqlite/src/**`, `experiments/sqlite-append-log/src/**`, any `migrations/**` or `*.sql` under `crates/` |
| format | `crates/lib/{cid,dasl,git}/src/**`, `crates/cas/{vfs,prolly,profile,oci}/src/**`, `crates/oci/spec/src/**`, `crates/git/{object,pack}/src/**`, any `SPEC.md` under `crates/` |
| protocol | `crates/cas/{workspace,query,object-index}/src/**`, `crates/app/{wiki,prover}/src/**`, `crates/git/{import,fs,query}/src/**` |
| vfs | `crates/cas/{mount,mount-workspace}/src/**`, the Python VFS and package modules |
| oci-registry | `crates/cas/{oci-serve,oci-registry}/src/**` |
| auth | files or directories under a crate's `src/` named `auth*`, `grant*`, `lease*`, `seal*` or `scope*` |

Model paths are Lean sources under `formal/`, `prototypes/cas-provider-laws/`,
and crate `formal/` directories. A spec-delta entry or a regenerated JSON file
by itself is not a model update. Exempt: `README.md`, `CHANGELOG.md` and `benches/**`
inside a crate.

The rule also guards the workspace and modelled crate manifests, the SQLite
append-log experiment manifest, the lockfile, Python package metadata, the
Python binding entry point and checked stream code. For a companion, `gh api`
needs pull-request read access to the allowlisted model repository. An unreadable
or documentation-only diff fails. It cannot tell whether the model
update matches the code change; that is the reviewer's part of the verdict.

## Run it locally

```sh
formal/lean-models.sh                 # needs the toolchain in prototypes/cas-provider-laws/lean-toolchain
python3 -B -m unittest discover --start-directory formal --pattern 'test_*.py'
git diff --name-only origin/main... > /tmp/changed.txt
python3 -B formal/spec_drift.py --files /tmp/changed.txt --body description.md
```
