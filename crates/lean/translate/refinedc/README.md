# Experimental RefinedC integer annotations to Lean

This dependency-free Rust tool elaborates a small scalar annotation subset into
`Silmaril.Cerberus.Assertion.RefinedC.Contract`. It preserves integer widths,
optional value refinements, positional argument types, ghost parameter names, and
all supported preconditions/postconditions. Generated Lean includes a goal and a
proved equivalence with the emitted contract's mathematical obligation. A separate
owned-byte path, described below, emits a concrete-memory contract with explicit
location ghosts.

The parser is **unverified**. These equivalences concern the generated Lean AST;
they do not prove agreement with RefinedC's parser, Iris interpretation, Lithium
proof search, generated Rocq goals, or executable C. Supplying an interpreter
execution certificate and adequate ghost/runtime valuations remains necessary.

```sh
cargo run --locked --manifest-path tools/refinedc-lean/Cargo.toml -- \
  tools/refinedc-lean/fixtures/add1.attributes > /tmp/RefinedAdd1.lean
lake build Silmaril.Cerberus.Assertion.RefinedC
lake env lean /tmp/RefinedAdd1.lean
tools/refinedc-lean/check.sh
# Tests, lint and generated fixture comparison without Lean dependencies:
tools/refinedc-lean/check.sh --rust-only
```

The CLI is `refinedc-lean <ANNOTATION-FILE|->`, with `-` reading stdin. Input must
contain only one annotation block: whitespace and consecutive `[[rc::...(...)]]`
attributes. It does not search a C file for selected annotations or skip comments.
Errors have nonzero status and produce no generated Lean. Unknown attributes,
unsupported payloads and trailing source text are errors.

Accepted attributes:

- `parameters("n : Z", ...)`: distinct ASCII ghost names with mathematical integer
  type `Z`. These are metadata, not inferred source local names. The client supplies
  explicit `before` and `after` environments and must justify stability/readback.
- `args("n @ int<i32>", ...)`: positional scalar argument refinements. A missing
  `args` attribute means the represented contract has zero arguments; this is not
  a check of a C function's arity.
- `returns("{n + 1} @ int<i32>")`: exactly one required return refinement.
- `requires("{n + 1 ≤ max_int i32}", ...)` and `ensures("{n = n}", ...)`:
  each payload is a braced pure integer formula built from comparisons, `True`,
  `False`, grouped conjunction `/\`, and disjunction `\/`. Repeated
  clauses and multiple payloads are all conjoined. The generated obligation is
  conditional; a false precondition makes it vacuous, so applications should also
  exhibit an actual call satisfying the precondition.

The fixed integer types are `i8/i16/i32/i64/u8/u16/u32/u64`. The Lean model checks
signed/unsigned representability **and** the optional equality refinement.
Unrefined `int<i32>` preserves the range but imposes no particular value.
Refinement expressions are a bare ghost name or braced mathematical expressions
with decimal literals, parentheses, unary minus, `+`, `-`, `*`, and supported
`min_int TYPE`/`max_int TYPE` constants. Decimal literals have no leading zeros
except `0`. Comparisons are Rocq `=`, `<`, `<=`/`≤`, `>`, `>=`/`≥`. In C attribute
strings each backslash must be escaped as `\\`; only this C escape is decoded.

General ownership, pointers outside the byte and uint64 subsets below, structs, existential
annotations, scalar `void`, target-dependent
`size_t`/`ssize_t`, arbitrary Rocq code, other string escapes/concatenation, native Boolean
operators, division/modulo, and all unrecognized attributes are rejected. In
particular, this translator does not discard ownership from an otherwise scalar
contract. Its strict arithmetic parser is shared directly with
`tools/assertion-lean/src/main.rs`; no external dependencies are needed.

## Source and licensing

Syntax and the three tiny attribute fixtures come from the official
[RefinedC repository](https://gitlab.mpi-sws.org/iris/refinedc) at revision
`2e89846baeaa7f65cbe17e3ae7297a8ed5b4feca`:

- `fixtures/identity.attributes`: `int_id2` in `tutorial/t01_basic.c`.
- `fixtures/add1.attributes`: `add1` in `tutorial/t01_basic.c` (attributes only;
  the intervening tutorial comment is omitted).
- `fixtures/constant.attributes`: `return1` in `examples/tests.c`.

These annotation excerpts retain the upstream BSD-3-Clause terms in
`fixtures/LICENSE.RefinedC`, copyright RefinedC developers and contributors.
The tutorial explicitly describes integer refinements as mathematical `Z` and
explains that arithmetic safety requires range side conditions. The fixture for
`add1` retains its overflow precondition rather than replacing fixed-width C
arithmetic with unrestricted addition.

The custom authored `max.attributes` fixture uses grouped Rocq conjunction and
disjunction to characterize the larger of two signed integers. The full check
compares the generated annotation by definitional equality with
`RefinedCMax.maxAnnotation`, proves its Lean goal for every signed32 pair, and
connects it to actual `C0.callFn` execution through both branches while preserving
arbitrary caller state. This fixture is independent of the upstream excerpts;
the explicit typed-Ail program remains a separate input from C source parsing.

## Owned byte pointers and void completion

A separate emission path accepts one or more distinct `p : loc` ghosts and
positional arguments `p @ &own<VALUE @ int<u8>>`, with exactly one
`ensures("own p : VALUE @ int<u8>")` per argument returning ownership at the
same location. Output clauses may appear in any order; argument order is retained.
Both input and output values are required singleton expressions. Integer ghosts
still have type `Z`; arithmetic and pure clauses cannot mention location ghosts.
All supported `requires` and additional pure `ensures` clauses are retained.
There are no mixed scalar/pointer arguments, unused location ghosts, changed output
locations, uninitialized cells, wider cells or nested ownership. Duplicate owned
outputs and missing owned postconditions are errors. Owned mode permits a missing
`returns` attribute (the tutorial's void convention) or exactly `returns("void")`;
scalar mode retains its existing required scalar return annotation.

One-pointer output remains `RefinedCOwnedFrontend.Contract`. Multiple pointers
emit `RefinedCOwnedBundleFrontend.Contract`, whose cells retain each pointer,
input and output expression. Both models use an explicit `LocEnv` mapping
locations to natural-number flat addresses, separately from `Pure.Env` integer
ghosts. The precondition checks positional pointer arguments, unsigned64 address
representability, concrete backed writable byte ownership, and pure requirements.
For multiple cells it also requires pairwise distinct concrete addresses, so their
exclusive byte footprints are disjoint. Distinct ghost names alone do not imply
distinct addresses; aliasing is explicitly excluded by the generated precondition.
The postcondition returns a concrete byte resource and all pure ensures.
`translatedGoal_correct` proves equivalence to this elaborated memory obligation.
Neither the obligation nor a pure proof alone asserts program execution.

The authored `owned-byte.attributes` fixture is checked by definitional equality
against `incrementContract`; the full check proves the freshly emitted goal along
with actual `C1.callFn` execution of the explicit pointer-increment program,
arbitrary disjoint resource frames and caller-state preservation. Concrete inputs
exist for every byte 0–254 and every frame byte. Input 255 has defined C wraparound
but cannot meet this fixture's mathematical-successor precondition. The void call's
interpreter completion result is zero, not an invented C return value.

Ownership syntax evidence, an exact mirror commit and file SHA-256 are recorded
in [fixtures/OWNERSHIP-SOURCE.md](fixtures/OWNERSHIP-SOURCE.md). The fixture is
adapted and authored, separate from the three pinned upstream scalar excerpts.
Location-to-address interpretation, source-to-typed-Ail correspondence, provenance,
and RefinedC's Iris/Caesium typing adequacy remain explicit unproved boundaries.

The authored `owned-swap.attributes` fixture exchanges two singleton values. It
retains two pure requirements and two pure ensures clauses as well as both owned
outputs. Parser tests also cover three owned pointers, reversed positional
arguments, reordered outputs, and rejection of duplicate, dropped, retargeted or
mixed scalar ownership. This extension does not add C pointer provenance.

`RefinedCOwnedLirFrontend` interprets both emitted owned contract models over
actual LIR byte memory. Its `Single` and `Bundle` pre/post/goal equivalences use
`C1LirMemory.Rel` for initial and final memories. Every target spatial assertion
retains separate `Access` evidence for source initialization and writability;
LIR bytes alone do not establish those properties. These generic equivalences
interpret contracts; an actual target execution proof remains a separate premise.

The fresh `owned-byte-lir-program.lean.inc` check derives a concrete safe byte
from the emitted precondition and proves actual LIR load/increment/store execution,
the emitted source goal, and its target-memory goal on the exact final memories.
The swap check also links both emitted owned outputs to an actual LIR return site.
These independently authored target fragments validate the chosen examples; they
do not establish a general C-to-LIR compiler or annotation parser correctness.

The [swap source/target validation guide](../../Silmaril/Compile/C/Sem/RefinedCOwnedSwapLir.md)
records the exact load/store block, concrete nonempty frames, and remaining
compiler, provenance and permission boundaries. The verification catalogue lists
the memory relation, increment execution, ownership-goal equivalences and swap
execution/contract cases separately.

## One owned uint64 pointer with positional scalar arguments

A separate route accepts exactly one declared location and one
`p @ &own<VALUE @ int<u64>>` argument, mixed with positional scalar integer
arguments. It emits `RefinedCOwnedUint64Frontend.Contract`; the legacy byte
fixtures and their generated Lean remain unchanged. Both owned values are
singleton expressions, and exactly one `ensures("own p : VALUE @ int<u64>")`
must return the same pointer's ownership. All supported pure requirements and
ensures are retained. A scalar return uses the existing fixed-width refinement;
`returns("void")` or an omitted return uses the explicit void completion model.

The generated goal has runtime `args`, `result`, source `initial`/`final` memories,
integer valuations and a separate location valuation. Argument matching retains
the pointer's position and each scalar's width and singleton refinement. The
owned span checks unsigned64 representability, eight backed initialized writable
bytes, and little-endian serialization. Its goal equivalence concerns the emitted
contract AST; parser correctness, pointer provenance and program execution remain
separate obligations.

`owned-u64-write.attributes` is an authored writer contract with old value `n`,
replacement argument `x`, output cell `x`, and full uint64 return `x`.
`owned-u64-void.attributes` checks the reverse pointer/scalar order, a signed32
scalar argument and void completion. Dropped or retargeted outputs, width changes,
multiple/unused location ghosts, duplicate parameter/argument annotations,
signed/wider/nested owned cells and mixed byte/uint64 ownership are rejected.
The frontend does not infer struct layouts or accept arbitrary ownership formulas.

The full check also assembles the freshly emitted writer contract with
`owned-u64-write-program.lean.inc`. Definitional equality identifies that AST with
the authored writer specification. It then proves the emitted Lean goal alongside
actual typed-Ail `C1.callFn`, actual LIR store/return, and full64 source readback.
Concrete precondition witnesses cover every old/input uint64 pair and every
neighboring frame byte, so the fixture proof does not rely on a false precondition.
The annotation parser and the independently authored function body remain separate.

## Library boundary

`covalence_lean_translate_refinedc::translate` exposes the existing compatibility
translation without CLI file or stdin handling. Its shared pure assertions now
come from the assertion library and lower through the structured term emitter.
Its owned-memory contracts and whole-file templates are still Lean-specific;
those need a separate domain IR before another prover can implement them.
