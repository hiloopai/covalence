> Covalence port: build with `cargo build --release -p covalence-lean-translate-wasm`.
> Binaries live in the workspace `target/release/`. Run Lean-backed scripts from
> your Silmaril checkout or set `SILMARIL_ROOT`; the generated terms require its
> pinned formal libraries. `WASM_LEAN` overrides the decoder executable.
> Historical `tools/wasm-lean` paths below refer to `crates/lean/translate/wasm`.

# wasm-lean: differential conformance pipeline

Quick-start pipeline for issues #630 (binary front end) and #631 (runner):
decode a `.wasm` binary into Silmaril's Core 3.0 syntax, run it through the
computable Lean pipeline, and compare against V8 (Node) and Wasmtime.

```
.wasm / .wat ──wasm-lean──▶ Gen.lean (def testModule : Silmaril.Wasm.Module)
                               │  lake env lean --run Gen.lean <export> <args>
                               ▼
        Silmaril.Wasm.Conformance.main: validate? → spectest link → instantiateInit?
                                         → start → invoke → runI (fuel)
                               ▼
                {"outcome":"values","values":["i32:0x0000002a"]}
```

## Commands

Run from the repository root (the Lean runner needs `lake env`). Build the decoder
once with `cargo build --release --offline --manifest-path tools/wasm-lean/Cargo.toml`
(the runners build it on first use otherwise).

| Task | Command |
| --- | --- |
| Decode to Lean | `tools/wasm-lean/target/release/wasm-lean [--main] file.wasm -o Gen.lean` |
| Text to binary | `tools/wasm-lean/target/release/wasm-lean wat2wasm file.wat -o file.wasm` |
| Export signatures | `tools/wasm-lean/target/release/wasm-lean exports file.wasm` |
| Lean runner | `node tools/wasm-lean/run-lean.mjs file.wasm [--fuel N] [--max-mem-pages N] [--max-table-elems N] <export> [args...]` |
| Lean validation only | `node tools/wasm-lean/run-lean.mjs file.wasm --validate` |
| Node (V8) runner | `node tools/wasm-lean/run-node.mjs file.wasm <export> [args...]` |
| Wasmtime runner | `node tools/wasm-lean/run-wasmtime.mjs file.wasm <export> [args...]` |
| Smoke test (all three) | `node tools/wasm-lean/smoke.mjs [tests/smoke.txt] [--jobs N] [--runners lean,node,wasmtime]` |
| Testsuite decode coverage | `node tools/wasm-lean/decode-coverage.mjs <spec>/test/core [--elaborate N]` |
| Official testsuite (#632) | `node tools/wasm-lean/testsuite.mjs <spec>/test/core [--only REGEX] [--jobs N] [--report FILE.md]` |
| Wasm 2.0 subset coverage | `node tools/wasm-lean/v2-coverage.mjs <spec>/test/core [--profile v2\|all] [--only REGEX] [--jobs N] [--report FILE.md] [--list]` |
| Harness self-check | `node tools/wasm-lean/testsuite.mjs tools/wasm-lean/tests/negative` (every assertion must fail) |
| Batch of calls (one module) | `node tools/wasm-lean/run-{lean,node}.mjs file.wasm --batch < calls.txt` |
| Differential fuzzing | `node tools/wasm-lean/fuzz-diff.mjs [--count N] [--profile scalar\|wide\|full\|mix] [--jobs J] [--out DIR]` |
| Re-run one fuzz module | `node tools/wasm-lean/fuzz-diff.mjs --replay m.wasm` |
| Minimize a discrepancy | `node tools/wasm-lean/fuzz-shrink.mjs m.wasm --call "f0 i32:0" [--pair lean,wasmtime]` |
| Install SpiderMonkey (opt-in) | `tools/wasm-lean/setup-browsers.sh` |
| JavaScriptCore runner (opt-in) | `node tools/wasm-lean/run-jsc.mjs file.wasm <export> [args...]` (also `--batch`, `--validate`) |
| SpiderMonkey runner (opt-in) | `node tools/wasm-lean/run-spidermonkey.mjs file.wasm <export> [args...]` (also `--batch`, `--validate`) |
| Engine feature matrix | `node tools/wasm-lean/features.mjs [--engines lean,wasmtime,node,jsc,spidermonkey] [--refresh]` |
| Smoke / fuzz with the browser engines | add `--browsers` (or `--engines lean,wasmtime,node,jsc,spidermonkey`) to `smoke.mjs` / `fuzz-diff.mjs` |
| Real Safari / Firefox (opt-in) | `node tools/wasm-lean/run-browser.mjs --check`; `... --browser safari\|firefox file.wasm <export> [args...]` |

Every runner accepts `.wat` as well as `.wasm` input (text is converted with the
`wat` crate). Wasmtime is taken from `$WASMTIME`, else `$WASM_TOOLS_BIN/wasmtime`
(default `executables on PATH`). Generated Lean files and
converted binaries are cached by content hash in `.lake/wasm-lean-cache`.

### Arguments and output

Arguments are `i32:V`, `i64:V` (decimal, optionally negative, or `0x` bits),
`f32:0xBITS`, `f64:0xBITS`, `v128:0xBITS` (Lean only), and `ref:null`.

Each runner prints one JSON line. `outcome` is one of `values`, `trap`,
`exception` (uncaught Wasm exception), `exhausted` (Lean: fuel; engines: call
stack), `invalid`, `unlinkable`, `malformed`, `unsupported`, `error`; a `reason`
string accompanies the non-value outcomes. Values are fixed-width hexadecimal bit
patterns (`i32:0x...`, `f64:0x...`, `v128:0x...` with lane 0 in the low bits);
references are `ref:null` or a non-null form. `smoke.mjs` compares outcomes after
normalizing NaNs (any NaN of a type is equal) and non-null references.

## Differential fuzzing (#633, #634)

`fuzz-diff.mjs` generates modules with `wasm-tools smith` and compares the three
runners. Each case index derives (by SHA-256 of `--seed-base` and the index) the
smith seed bytes, a random *export shape* (1–4 exported functions `f0..` with
numeric parameters and numeric/reference/v128 results, passed as `smith
--exports` so every module has callable exports), and the argument vectors
(all-zero, all-one, all-minus-one, `INT_MIN`/canonical NaN, and two random picks
from a pool of edge values). Modules use `--ensure-termination` (`--smith-fuel`,
default 1000), no imports, half of them `--disallow-traps`, and NaN
canonicalization unless `--no-canon-nans`. Profiles: `scalar` (MVP, bulk memory,
tail calls, multi-value), `wide` (+ reference types, multi-memory, memory64,
extended-const), `full` (+ GC, exceptions, SIMD); `mix` cycles 2:1:1.

Lean, Node and the opt-in JS shells (`--browsers`, see below) run a whole
module's calls as one `--batch` (fresh instance per call); Wasmtime runs one
`wasmtime run --invoke` per call. The Lean batch runs in
its own process group, killed after `--lean-timeout` seconds (default 900) or
above `--lean-max-rss` MB (default 4096). An engine result `unsupported` (a type
that cannot cross the JS boundary, a feature the engine lacks) leaves that
engine out of the call's comparison. Verdicts per call: `agree`;
`inconclusive` (a side is `exhausted` or timed out, the rest agree; allocation
failures such as a huge `array.new` count as exhaustion); `engine-reject` (an
engine rejects a module wasm-tools and Lean accept); `engine-crash` (a JS shell
died on a signal, the rest agree); `DISAGREE`. Each summary line also counts,
per engine, the calls it agreed on (`agreedBy`) and was left out of
(`unsupportedBy`). Results go to
`DIR/results.jsonl` (default `.lake/fuzz-diff`), and every case that does not
fully agree keeps its seed, smith arguments, module, calls and results under
`DIR/cases/<i>/`. `--cases i,j,...` re-runs chosen indices (e.g. with a smaller
`--smith-fuel`: the module differs only in its fuel constant).

`fuzz-shrink.mjs` wraps `wasm-tools shrink`: a candidate stays interesting while
it validates, and the two runners of `--pair` give conclusive, different results
for the call.

## Browser engines (opt-in, #634)

Off by default: `smoke.mjs` and `fuzz-diff.mjs` compare Lean, Wasmtime and Node
unless given `--browsers` (adds `jsc` and `spidermonkey`) or an explicit
`--engines`/`--runners` list. `fuzz-shrink.mjs --pair lean,jsc` works with any
runner name.

* **Safari: JavaScriptCore.** `run-jsc.mjs` uses the `jsc` shell that ships with
  macOS (`/System/Library/Frameworks/JavaScriptCore.framework/Versions/A/Helpers/jsc`,
  override with `$JSC`); nothing to install. Flags: `--useWasmMemory64=true`
  (memory64 is off by default and implemented only in the IPInt tier). Relaxed
  SIMD stays off: `--useWasmRelaxedSIMD=true` aborts the shell unless the IPInt
  SIMD interpreter is also turned off, so it is enabled only with
  `JSC_RELAXED_SIMD=1` (adds `--useWasmIPIntSIMD=false --useWasmRelaxedSIMD=true`).
  GC, typed function references, exnref, tail calls, SIMD and extended-const are
  on by default. JSC has no multi-memory and no table64.
* **Firefox: SpiderMonkey.** `setup-browsers.sh` downloads Mozilla's official
  `jsshell-mac.zip` of Firefox **157.0** (universal x86_64/arm64; SHA-256
  `4bae41d92fbabf87885fb69725c1c5a691ea88bb32e059f56cc81fae025f7bd5`, the
  release's `SHA256SUMS` value) from archive.mozilla.org into
  `$HOME/.cache/covalence/lean/jsshell` (`$JSSHELL_DIR`; override the
  pin with `$JSSHELL_VERSION`/`$JSSHELL_SHA256`). `run-spidermonkey.mjs` runs
  `$SPIDERMONKEY`, else `$JSSHELL_DIR/js`. Flags: `-P wasm_relaxed_simd=true`
  only: in SpiderMonkey 157, GC, exnref, memory64, multi-memory and tail calls
  have shipped and have no pref left, and the old `--wasm-gc`-style flags
  abort the shell ("Wasm shell flags are now using prefs").

Both runners drive `shell-harness.js`, a plain script that runs in either shell
(and in a browser page): it reads the plan (`read(path)`) and the module bytes
(`readbuffer`, `read(path, "binary")` or `os.file.readFile`, whichever exists),
instantiates a fresh instance per call, and prints the run-node.mjs JSON lines
(values as bit patterns, `trap`, `exception`, `exhausted` for stack overflow and
allocation failure, `invalid`, `unsupported` for v128/exnref at the JS boundary).

**Feature matrix.** `features.mjs` runs one tiny probe module per feature
through each runner (a probe passes when its `run` export returns 42) and caches
the matrix per engine binary and flags in `.lake/wasm-lean-cache`. With the
versions above (macOS 26.5.1, Node 24, Wasmtime from `$WASM_TOOLS_BIN`):

| feature | lean | wasmtime | node | jsc | spidermonkey |
| --- | --- | --- | --- | --- | --- |
| multi-value, sign-extension, sat-float-to-int, bulk-memory, reference-types, extended-const, tail-call | yes | yes | yes | yes | yes |
| multi-memory | yes | yes | yes | **no** | yes |
| memory64 | yes | yes | yes | yes (flag) | yes |
| table64 | yes | yes | yes | **no** | yes |
| simd | yes | yes | yes | yes | yes |
| relaxed-simd | yes | yes | yes | **no** (`JSC_RELAXED_SIMD=1`: yes) | yes |
| function-references, gc, exceptions, exnref | yes | yes | yes | yes | yes |

When a shell rejects a module, the runner asks `wasm-tools validate` which of
the engine's missing features the module needs (validation fails with the
feature turned off); if any, the module is `unsupported` on that engine, not
`invalid`, and drops out of the comparison like any `unsupported` engine result.

**Known engine bugs** found this way are kept as reproducers in
`tests/engine-bugs/` (not reported upstream). JSC rejects valid modules with
`br_on_null`/`br_on_cast` to a label of depth >= 1 in unreachable code, and
with `any.convert_extern`/`i31.get_s`/`i31.get_u` on a bottom-type operand
(`noextern`, `none`); the fuzzer classifies these as `engine-reject`. JSC's
OMG tier also crashes (SIGKILL from a B3 `fixSSA` assertion) on a recursive
function (`jsc-omg-fixssa-crash.wat`). A shell that dies on a signal reports
`crash`; `fuzz-diff.mjs` gives such a call the verdict `engine-crash` (logged,
not a discrepancy, since an outside OOM kill looks the same). The JS shells
print each result as soon as it is known, so the calls before a crash keep
their results.

**Real browsers** (`run-browser.mjs`, optional, for spot checks; not wired into
the fuzzer). It evaluates `shell-harness.js` in an `about:blank` page over
WebDriver. Safari uses `safaridriver`, which needs a one-time setup that only the
user can do: `sudo safaridriver --enable`, then in Safari > Settings > Advanced
"Show features for web developers", then Develop > "Allow Remote Automation".
The runner detects a disabled driver and prints these steps. Headless Firefox
needs `geckodriver` (`$GECKODRIVER` or PATH) and Firefox (`$FIREFOX`, default
`/Applications/Firefox.app`); without them the runner reports
`unsupported: headless Firefox not available`. `--check` reports both.

## Lean runner profile

`Silmaril/Wasm/Conformance/Runner.lean`: the deterministic single-threaded
profile (`SingleThreaded.profile`): canonical NaNs, the default relaxed-SIMD
choice. **Grow policy:** `memory.grow`/`table.grow` fail exactly when the new
size is invalid (above the declared maximum or the address-space bound) or above
the runner cap: 16384 pages (1 GiB) of memory, 10^7 table elements (overridable
with `--max-mem-pages`/`--max-table-elems`). The Wasmtime runner passes the same
caps (`-W max-memory-size`, `-W max-table-elements`) together with
`-W nan-canonicalization=y -W relaxed-simd-deterministic=y`; V8's limits are its
own (memory32 up to 65536 pages). Default fuel is 10^6 interpreter steps.

Imports: only the testsuite's `spectest` module (`spectestModule`, a Wasm module
whose `print*` functions are no-ops; `spectest.wat` is the same module for
Wasmtime's `--preload`, and Node gets an equivalent JS object). Other imports
report `unsupported`.

`Silmaril/Wasm/Execution/Core/GrowImpl.lean` adds `@[csimp]` replacements for
`MemInst.grow?`/`TableInst.grow?`: their `∀ j, max = some j → …` test was decided
by enumerating `Fin (2^64)`, so compiled `memory.grow`/`table.grow` never
terminated. The proof-side definitions are unchanged.

**Performance.** `lake env lean --run` interprets the IR: ~250k steps/s for flat
loops, plus ~3 s to load the environment and elaborate the module. Each step
re-traverses the nested `LABEL`/`FRAME` context, so deep recursion costs
O(depth) per step (a 20000-step unbounded recursion takes minutes). Compiling a
native runner executable is the obvious next step.

## Testsuite harness (`testsuite.mjs`)

Runs `.wast` scripts end to end through the Lean pipeline. Per file:
`wasm-tools json-from-wast` (from `$WASM_TOOLS_BIN`) splits the script; every
binary module is decoded with `wasm-lean --ns M<k>` into one generated file
(`.lake/wasm-lean-suite/<name>/Gen.lean`), and the commands become a plan
(`plan.jsonl`). `lake env lean --run Gen.lean plan.jsonl` replays the plan with
`Silmaril/Wasm/Conformance/Script.lean`: one persistent store, the `spectest`
instance pre-registered, `register`/named modules/`module_definition`, imports
resolved against registered instances, instantiation by `instantiateInit?` (and,
when that fails, `prepare?` + `runI` so a trapping instantiation leaves its
partial writes in the store). The harness then matches each result:
`assert_return` values (NaN classes `nan:canonical`/`nan:arithmetic`, per-lane
`v128`, `either`, reference kinds and `ref.extern N`/`ref.host N`),
`assert_trap`/`assert_exception`/`assert_exhaustion` by outcome only (no message
text), `assert_invalid` by `validate?`, `assert_unlinkable`/`assert_uninstantiable`
by the instantiation outcome, and binary `assert_malformed` by the decoder. Text
`assert_malformed` checks only the text front end (the `wat` crate) and is counted
separately. `assert_exhaustion` uses a small fuel budget (`--exhaust-fuel`, 3000):
the Lean semantics has no call-stack bound, so fuel exhaustion stands in for it.
A file with a non-exhaustion command out of fuel (default 10^7 steps) is rerun
once with `--retry-fuel` (10^8). A form `json-from-wast` cannot parse is blanked
out and reported `unsupported`; a crash restarts the replay past the crashing
command. Results go to `.lake/wasm-lean-suite/{results,summary}.json`.

## Wasm 2.0 subset coverage (`v2-coverage.mjs`)

`Silmaril/Wasm/V2/**` is an independent, **relational** formalization of WebAssembly
2.0: there is no executable 2.0 interpreter and no decidable 2.0 validator to run the
testsuite against. What is computable is the syntactic retraction

```
Silmaril.Wasm.V2.Module.ofCore? : Wasm.Module → Option V2.Module
```

which recognises exactly the 2.0 image of the Core 3.0 source syntax, together with
its two sections `V2.Module.toCore` (syntax-faithful) and `V2.Module.toCoreBinary`
(decoder-faithful; issue #651). So `v2-coverage.mjs` answers a narrower but honest
question, per module of the suite:

1. does the existing Core 3.0 decoder (`wasm-lean`) decode it?
2. does `V2.Module.ofCore?` accept the result — i.e. is the module **inside the
   Wasm 2.0 fragment**? If not, which Core 3.0 feature puts it outside?
3. for the ones inside, does the round trip give the decoded module back?

Pipeline per `.wast`: `wasm-tools json-from-wast` splits the script (as in
`testsuite.mjs`); every module of a command that should decode goes through
`wasm-lean --ns M<k>` into one generated Lean file; that file is run with
`lean --run` and prints one JSON verdict per module. The `lake env` environment is
captured **once** and the per-file `lean` runs use it directly, so a `--jobs N` run
does not contend for the Lake build lock (set `$SILMARIL_LAKE_LOCK` to take the lock
for that one `lake env printenv` call). `wasm-tools` comes from `$WASM_TOOLS_BIN`
(`cargo install wasm-tools --version 1.259.0 --locked --root <dir>` gives a matching
one on a box that has none); `--list` prints the selected files without needing it.

**Verdicts.** `exact` — `toCore` returns the decoded module. `binary` —
`toCoreBinary` does: the Core 3.0 decoder types a function-index element segment
`(ref func)` where the 2.0 abstract syntax says `funcref` (#651). `elemtype` — the
two agree only after `Module.binaryRetype` is applied to **both**: the module mixes
the two legal encodings of one 2.0 segment, e.g. `(elem funcref)` next to
`(elem func)`, which are the same 2.0 segment `ELEM FUNCREF [] PASSIVE` written as
`Belem` kind 5 and kind 1 and decoded by Core 3.0 to `funcref` and to `(ref func)`
respectively. `MISMATCH` — none of the three: that is a bug in `toCore`/`ofCore?`,
reported in full and with a non-zero exit code. `out` — outside the fragment, with
the reasons.

Equality is compared on the derived `Repr` normal form: `Silmaril.Wasm.Module` has
no `DecidableEq` (`Data.bytes` is a `ByteArray`, `Instr` derives only `Repr`).

**What is run.** `--profile v2` (110 files) is the 2.0 surface, picked by feature
from the proposals 2.0 absorbed plus the 1.0 surface they changed: all 59
`simd/simd_*.wast` (fixed-width SIMD); all 8 `bulk-memory/*.wast`; `elem`, `ref`,
`ref_func`, `ref_is_null`, `ref_null`, `select`, `table`, `table_get`, `table_grow`,
`table_set`, `table_size`, `linking` (reference types); `block`, `br`, `br_if`,
`br_table`, `call`, `call_indirect`, `func`, `if`, `loop`, `return`, `type`,
`unreached-valid` (multi-value — the suite has **no** `multi_value.wast`, the
proposal's tests were folded into these files); `conversions`, `i32`, `i64` (sign
extension, non-trapping float-to-int); and `data`, `memory`, `memory_grow`,
`memory_redundancy`, `memory_size`, `memory_trap`, `f32`, `f32_bitwise`, `f32_cmp`,
`f64`, `f64_bitwise`, `f64_cmp`, `global`, `start`, `binary`, `binary-leb128`.

`--profile all` (150 files) adds every remaining `test/core` file that is not a
post-2.0 proposal, for a wider base: `address`, `align`, `comments`, `const`,
`custom`, `endianness`, `exports`, `fac`, `float_exprs`, `float_literals`,
`float_memory`, `float_misc`, `forward`, `func_ptrs`, `id`, `imports`,
`inline-module`, `int_exprs`, `int_literals`, `labels`, `left-to-right`, `load`,
`local_get`, `local_set`, `local_tee`, `names`, `nop`, `skip-stack-guard-page`,
`stack`, `store`, `switch`, `token`, `traps`, `unreachable`, `unreached-invalid`,
`unwind`, `utf8-custom-section-id`, `utf8-import-field`, `utf8-import-module`,
`utf8-invalid-encoding`.

**What is excluded, and why.** Post-2.0 proposals have no 2.0 reading at all, so
running them would only measure how much of 3.0 is not 2.0: the directories `gc/`,
`exceptions/`, `memory64/`, `multi-memory/`, `relaxed-simd/`, and the files
`br_on_non_null`, `br_on_null`, `call_ref`, `local_init`, `ref_as_non_null` (typed
function references), `return_call`, `return_call_indirect`, `return_call_ref`
(tail calls), `type-canon`, `type-equivalence`, `type-rec` (the GC type system),
and `annotations`, `instance`, `obsolete-keywords` (3.0 text/script surface, not a
module-level feature). `assert_invalid` and `assert_malformed` modules are also
left out: they are not valid Wasm, so "is this inside the 2.0 fragment" is not a
meaningful question about them — only `module`, `module_definition`,
`assert_unlinkable`, `assert_uninstantiable` and module-carrying `assert_trap`
commands are checked.

**Results** (pinned suite `608711107b7f1edb13efd57b7d79b49477462d36`, full report at
`~/wasm2aux/v2-coverage.md`):

| profile | files | modules decoded | inside 2.0 | exact / binary / elemtype | outside 2.0 | MISMATCH |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `v2` | 110 | 1024 | 967 (94.4%) | 799 / 92 / 76 | 57 | **0** |
| `all` | 150 | 1871 | 1807 (96.6%) | 1628 / 103 / 76 | 64 | **0** |

Every module decoded; nothing was rejected by the decoder, and **no module inside
the fragment fails the round trip**. The 57 modules outside the fragment are all
genuinely post-2.0, and the harness names the feature: typed-reference table element
types (22), typed-reference global imports (24) and table imports (3) in
`linking.wast`, non-singleton/non-final rec groups (7), typed-reference global types
(4) and `ref.null $t` initializers (3), `ref.null`/`ref.eq`/`call_ref`/
`ref.as_non_null`/`br_on_null` in function bodies, an `array.new_default` element
initializer, a 3.0 block type, the explicit table initializer of `table.wast:93`
(2.0 tables have no initializer expression), and the two
`v128.load8_lane`/`v128.store8_lane` on **memory 1** in `simd/simd_memory-multi.wast`
— that file is named `simd_*` but tests multi-memory, and the harness classifies it
correctly rather than hiding it.

Proved witnesses for the 2.0 binary grammar itself live in
`Silmaril/Wasm/V2/Binary/Examples.lean`: four modules (empty; a type/function/code
module; a memory with an active data segment; a table, a global and a named export),
each with its byte string and a derivation of `V2.Binary.Encodes bytes m`, plus the
uniqueness corollaries from `Module.functional`. The byte strings are exactly what
`wasm-lean wat2wasm` emits for the corresponding text modules.

## Decoder coverage (`wasm-lean`)

Supported (everything in the Wasm 3.0 core syntax): all types including
recursion groups, subtyping and final types, struct/array/packed fields, typed
references; imports/exports of all five extern kinds; functions, globals,
memories (memory64, multi-memory), tables (table64, initializer expressions),
element segments (all eight encodings, passive/active/declarative), data
segments (with the data-count check), tags, start; every 3.0 instruction: MVP,
sign extension, saturating truncation, bulk memory, reference types, typed
function references, tail calls, GC, exceptions (`try_table`/`throw`/`throw_ref`),
SIMD and relaxed SIMD (all 494 `wasmparser` operators of these proposals). The
whole 3.0 testsuite (5133 modules from `module`/`assert_invalid`/
`assert_unlinkable`/`assert_uninstantiable` commands) decodes, except `gc/type-subtyping.wast`, which `wasm-tools json-from-wast` 1.259 cannot parse; 80 sampled generated files elaborate.

Rejected with `UNSUPPORTED: <what>` (exit code 3): threads and atomics, shared
memories/tables/globals/types (shared-everything-threads), legacy exception
handling (`try`/`catch`/`delegate`/`rethrow`), stack switching (continuation
types and instructions), custom descriptors (exact types, descriptor clauses),
wide arithmetic, memory control, custom page sizes, compact imports, component
binaries. Malformed binaries (including section ids outside 0..13 and more than
2^32 - 1 locals) exit with `MALFORMED: <why>` (code 2); custom sections (names
etc.) are ignored. `--ns NAME` emits a header-less fragment defining
`NAME.testModule`, for multi-module files.
