# Port inventory and compatibility

Source snapshot: upstream Silmaril main,
`288ee492ad09224b78ac44f8456e2ffcd6482384`. The live Silmaril checkouts were not
modified. Imported Rust components retain their MIT OR Apache-2.0 licensing;
this is reflected in the package metadata, including the mixed `.olean` and
Python packages. Covalence's existing MIT and Apache license texts apply to
these choices. New Covalence export/check code uses the workspace license.

| Source component | Covalence destination | Integration |
| --- | --- | --- |
| `tools/lean-graph/crates/olean` | `crates/lean/olean/src/schema` | Semantic reader alongside the existing envelope API |
| lean-graph model/store/analyze/session/web/cli | `crates/lean/graph/*` | Workspace libraries and `lean-graph` executable |
| lean-graph Python native and wrappers | Existing `crates/python`, `covalence.lean_graph` | One Covalence wheel; optional NumPy/NetworkX/Arrow conversions |
| Shared graph viewer assets | `crates/lean/graph/web/src/assets/shared` | Local assets and headless tests |
| Lean lexer/header/outline | `crates/lean/source` | Workspace library and umbrella re-export |
| Proof gate, audit, spec, replay ledger | `crates/lean/project` | Compatibility library and `lean-project` executable |
| Lean audit/spec/lint/replay/obligation/dependency scripts | `tools/lean/project` | Source tools requiring the Silmaril Lake environment |
| Verification export/check/schema/provenance helpers | `tools/lean/verification` | Source tools retaining their Silmaril protocol dependencies |
| wasm-lean | `crates/lean/translate/wasm` | Workspace executable; conformance drivers need external engines and Silmaril |
| hscore-lean | `crates/lean/translate/hscore` | Workspace library/executable; upstream profile and emitter skeletons panic |
| clif-lean | `crates/lean/translate/clif` | Workspace executable; COLORE corpus is external |
| casl-lean | `crates/lean/translate/casl` | Upstream skeleton; unimplemented paths panic, Hets corpus is external |
| assertion-lean, refinedc-lean | `crates/lean/translate/{assertion,refinedc}` | Workspace executables |
| ail-lean, binaryen-lean, cake-ils, cake-lean, cerb-lean, core-elab, core-lean | `tools/lean/*` | Lean drivers requiring their Silmaril formal-library imports |
| cfront | `tools/lean/cfront` | Lean front end and Python diagnostics/fuzz helpers; needs Silmaril |

This migrates the identified Lean tool stack, not Silmaril's theorem library,
project-specific build orchestrator or every verification campaign and corpus.
The separate wasm-accel record/store/executor/checker stack is not folded into
this Lean port: it is a separate general execution protocol and deserves its
own integration and authority review before use as a kernel accelerator.

## Running compilers

`cargo build --workspace` builds all Rust libraries and translator binaries.
For example:

```sh
cargo run -p covalence-lean-translate-wasm -- --help
cargo run -p covalence-lean-translate-hscore -- --help
cargo run -p covalence-lean-translate-clif -- --help
cargo run -p covalence-lean-project -- --project /path/to/silmaril gate --help
```

The emitted Lean imports Silmaril's formal encodings. Validate it with the
source project's pinned `lake env lean`, using that project's dependency closure.
A successful Rust build or golden emitter test does not establish that generated
Lean elaborates. Haskell Core is an upstream skeleton with unimplemented profile and emitter
paths. CASL is also an upstream skeleton: lexer, parser, printer, database build and emitter
contain `todo!()` paths that panic and are not usable translations yet. The
other upstream compilers also have different maturity levels and may
reject inputs or leave explicitly unsupported cases. They are experimental
translators, not claims of complete language coverage.

Imported component READMEs preserve source-project usage history. Their old
`tools/*-lean` paths map to the destinations above, and their issue references
are historical context, not requirements for Covalence users. The wasm runner
uses `SILMARIL_ROOT` or the working directory as the project, and uses the
workspace-built binary unless `WASM_LEAN` overrides it. Source-only drivers and
Python campaign scripts have not all been made project-independent. Do not run
them against the Covalence root expecting a Silmaril Lean environment.

## Validation

`./bin/glu ci` owns Rust and wheel validation. Core Python tests use the ported
11-module Silmaril Elgot facts fixture without optional packages. Additional
interop tests under `crates/lean/tests/python` compare degree/PageRank and graph
exports with NetworkX; install pytest, NumPy, SciPy and NetworkX to run them.
Viewer tests use Node's built-in test runner. Lean compiler and nanoda tests
require explicit external toolchains; external corpus tests are named and
ignored by default, with required environment variables stated in each test.

`crates/lean/scripts/analyze_project.py --project /path/to/silmaril --module
Silmaril.Elgot.Basic --db /tmp/graph.sqlite` exercises the Python API on existing
`.olean` files. `--facts crates/lean/graph/store/tests/fixtures/elgot.facts.json`
uses the portable fixture instead. `export_cas.py` round-trips NDJSON through a
persistent SQLite CAS. These scripts never build the selected project.
