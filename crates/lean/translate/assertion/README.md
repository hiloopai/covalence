# assertion-lean

A fail-closed translator for a small **mathematical integer**
fragment shared by ACSL/Frama-C and CN pure assertions. It emits the common
`Silmaril.Cerberus.Assertion.Pure` AST, Lean proof obligations, and proved
`Goal_correct` equivalences between those obligations and the AST's declarative
semantics. The Rust parser is an **unverified elaboration boundary**: the Lean
proofs certify the generated AST, not that Rust faithfully parsed an arbitrary
Frama-C or CN source file. This tool neither invokes nor replaces either checker.

```sh
cargo run -p covalence-lean-translate-assertion -- \
  acsl contract crates/lean/translate/assertion/fixtures/acsl.contract > /tmp/Contract.lean
# From a project providing the Silmaril formal library:
lake env lean /tmp/Contract.lean
```

The CLI is `assertion-lean <acsl|cn> <assertion|contract> <FILE|->`. `-` reads
standard input. Input must be assertion text or contract clauses, optionally
wrapped in one complete `/*@ ... */` (ACSL) or `/*@ ... @*/` (CN) annotation.
It does not extract annotations from a whole C file. Errors produce a nonzero
status and no Lean output.

Supported syntax:

- Decimal integer literals of arbitrary size (no leading zeros except `0`); ASCII identifiers; unary minus;
  binary `+`, `-`, `*`; parentheses.
- Comparisons `==`, `!=`, `<`, `<=`, `>`, `>=`; Boolean `!`, `&&`, `||`.
  Negation requires a parenthesized formula or Boolean constant (e.g. `!(x == 0)`);
  bare `!x == 0` is rejected to avoid source-precedence ambiguity.
- ACSL `\true`, `\false`, and right-associative `==>`; CN `true`, `false`.
- ACSL `\result` in `ensures` and standalone post-assertion mode, elaborated to
  the reserved environment key `"$result"`. It is rejected in `requires` and CN.
- Repeated `requires FORMULA;` and `ensures FORMULA;` clauses, conjoined within
  each group. A missing group is true; an empty contract is rejected.

All identifiers denote values in an explicit `String → Int` environment. This is
appropriate only after establishing mathematical integer typing and the mapping
from source names to semantic values. In particular, interpreting CN `i32`,
`u32`, or C arithmetic as these unbounded operations requires a separate range
and representation argument. There is no implicit C promotion, wraparound,
pointer dereference, heap, ownership, or undefined-behavior model in this parser.
CN's `return` is accepted as the ordinary environment key `"return"`. The client
must explicitly map that key to the observed result; the parser does not infer a
return type or read an execution state. ACSL `\result` instead uses `"$result"`,
which is distinct from an ordinary source variable named `result` and cannot be
spelled as a source identifier. Clients must explicitly map this reserved key to
the observed return value. The CN
fixture demonstrates this convention. A precondition formula and a postcondition
formula are emitted separately; they
are not, on their own, a proved program contract.

Unsupported constructs are errors, including `\old`, CN `take` and
resource assertions, quantifiers, calls, division/remainder, machine integer
suffixes, octal/leading-zero literals, strings, escaped identifiers, additional comments, ACSL `assigns`,
behaviors, and unparsed trailing clauses. The two syntaxes are intentionally
restricted independently: CN input does not accept ACSL implication or constants.
Contract keywords use the surface conventions documented in the
[ACSL reference](https://www.frama-c.com/html/acsl.html) and
[CN tutorial](https://rems-project.github.io/cn-tutorial/).

`fixtures/*Generated.lean` are checked-in output examples; regenerate using the
corresponding `.contract` files. They compile against the assertion module.
Current tests cover grouping and precedence, arbitrary-size literals, both
annotation forms, multiple clauses, complete input consumption, and rejection of
unsupported obligations and injection-shaped inputs. This is a small starting
point for relating richer typed source assertions to executable Ail/Core states.

The full `check.sh` also prepends the executable-Ail example import to the generated
CN fixture and appends `fixtures/CnExecutionProof.lean.inc`. This proves that the
actual generated precondition holds initially and the generated postcondition holds
of the concrete interpreter execution returning 256 from input 255. The custom
view explicitly maps CN `return` to the raw interpreter result and `x` to local
slot zero. It does not interpret this result as a modulo-256 process status.
Build `Silmaril.Compile.C.Sem.AssertionExecutionChecks` before this full check;
`--rust-only` skips all Lean compilation and these integration proofs.

The `acsl-add1.contract` fixture uses real ACSL `\result`. The full check proves
its freshly generated precondition equivalent to the safe signed32 increment
range, and proves its generated postcondition for **every** admissible input and
arbitrary caller state through actual `C0.callFn`. It maps `"$result"` to the
actual function return and `x` to the actual argument, with caller state restored.
Build `Silmaril.Compile.C.Sem.RefinedCPrograms` before running this check. This
proof certifies the explicitly written typed-Ail function; correspondence with
parsing a whole C function and frame clauses such as `assigns nothing` is still
outside the parser. `\old` remains rejected rather than assuming a snapshot.

The `cn-ir-branch.contract` fixture connects freshly generated CN pure assertions
to structural Cminor VCs. Its AST is checked by definitional equality against the
proved branch assertion (including the frontend's conjunction wrapper). For every
unsigned32 input and arbitrary initial environment, the generated precondition is
true of the explicit input readback, and actual increment/branch execution succeeds
with the generated postcondition true of the actual return and final local slot.
This covers wrapping as well as ordinary increments. Build
`Silmaril.CompCert.VCChecks` first. This verifies the explicit IR program and adapted
pure formula, without claiming full CN source parsing or upstream CN VCG adequacy.

The `cn-ir-mutable.contract` fixture continues through checked statement lowering
to actual LIR execution. For every uint32 input, its generated assertion observes
both the mutated local and returned value, with an explicit original-input ghost
and a wraparound case at `0xffffffff`. `MutableAssertion` proves the explicit
Clight/Cminor program and the actual LIR contract for arbitrary initialized
machines, incoming locals, slots and memory. The full check regenerates the AST,
checks it by definitional equality and compiles the emitted assertion proof.
Build `Silmaril.CompCert.MutableAssertion` before running it.

The CN and ACSL `*-owned-uint64-write.contract` fixtures admit the entire unsigned64
range and require the returned word, stored word, and preserved neighboring byte.
Fresh generated goals are checked against the actual authored C1 writer call and
actual LIR store/return for every old nine-byte memory and every 64-bit input.
`RefinedCOwnedScalarWriteReadback` constructs the source view with real C1 uint64
and u8 loads, and the target view with real LIR loads. Input/returned ghosts are
tied to the actual call and return. The proof fixtures establish postgoals and
assertion-truth equivalence on matching load views; a separate check relates both
dialects' full generated ASTs and goals. These fixtures use explicit normalized
byte ownership, without claiming upstream parser or separation-logic adequacy.

The uint64 writer fixtures also prove their fresh CN/ACSL goals on the reached
RV64 machine's physical memory. `RefinedCOwnedScalarWritePhysicalReadback`
reconstructs the two real loads from physical bytes at `space.memBase + address`;
each consumed byte has backing evidence. The returned observation is read from
actual machine `a0`. For every old memory and input word, the proof retains the
actual C1 call and fetched machine reachability/stopped witness, and equates the
generated physical postgoal with source assertion truth on actual source loads.

## Library and backend boundaries

`parse(source, Syntax, Mode)` produces a mathematical assertion AST with typed
operators. `lower` selects the Silmaril pure-assertion library profile and builds
a `covalence-proof-ir::Module`, including explicit correctness proof terms.
A caller chooses a `Backend` to render it. The CLI selects `covalence-lean-emit`;
the parser and lowering do not print source or access files. RefinedC imports
this library normally instead of including the CLI source.

The assertion AST is the target-independent semantic layer. The lowered module
still refers to the selected library; retargeting to another prover requires
corresponding library bindings and correctness proofs. It is not automatic proof
translation.

```rust
use covalence_lean_translate_assertion::{parse, lower, Syntax, Mode};
use covalence_proof_ir::Backend;
let contract = parse("x > 0", Syntax::Acsl, Mode::Assertion)?;
let module = lower(&contract, Mode::Assertion)?;
let source = covalence_lean_emit::Lean::default().emit(&module)?;
assert!(source.contains("translatedAssertionGoal_correct"));
# Ok::<(), Box<dyn std::error::Error>>(())
```
