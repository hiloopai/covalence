# Covalence kernel replay driver

`covalence-kernel` provides `KernelSession`, a convenient injected-CAS facade
around the [stateless trusted kernel](../tcb/kernel/README.md). The session
checks certificate DAGs and reports `Receipt { proof, judgment }`. A receipt is
ordinary reporting data. Inference authority lives in the opaque `Thm` produced
by `covalence-tcb-kernel`, never in a stored judgment or cache membership.

The driver retains `Arc<dyn Cas>`, a dense `Vec<Thm>` and a CID-to-index map.
`theorem(cid)` checks replay and returns the theorem itself; `.seq()` exposes its
immutable `Sequent`. `checked_len` and `cached_theorem` expose convenient dense
bookkeeping without granting a caller a theorem constructor. Pure inference
works across sessions and stores without requiring this driver.

`intern` and `insert_block` store untrusted data. Reads authenticate the requested
CID through checked `get_fact`, require DRISL, and reject noncanonical bytes.
`submit` stores and checks a certificate; `replay` reconstructs its derivation.
The cache only holds TCB-derived values, and a fresh session checks the DAG again.
`cas()` exposes the backend but cannot populate the cache. Application code owns
store enumeration, component bundles and HTTP routes.

`define(body)` / `define_json(body)` validate a closed term body, store its
`vc.cov.def#term` record and return its CID. A `tm#const` referring to this record
must carry its actual checked type. Opaque `def#decl` references remain supported
and cannot acquire arithmetic semantics through a display name. Named type
variables (`ty#var`) and opaque nominal type names (`ty#const`) are separate
type constructors. Nominal names require no content lookup or type declaration.
Representation laws require the checked subtype boundary.

## Named terms and equality classes

Variables are typed names, and binders contain the variable itself. For example,
this debugging JSON denotes `∀x : Nat. x = x`:

```json
{
  "$type": "vc.cov.tm#forall",
  "var": {"$type": "vc.cov.tm#var", "name": "x", "ty": {"$type": "vc.cov.ty#nat"}},
  "body": {
    "$type": "vc.cov.tm#eq",
    "args": [
      {"$type": "vc.cov.tm#var", "name": "x", "ty": {"$type": "vc.cov.ty#nat"}},
      {"$type": "vc.cov.tm#var", "name": "x", "ty": {"$type": "vc.cov.ty#nat"}}
    ]
  }
}
```

`proof#forallElim` takes a checked premise link and a typed argument, which may
contain free named variables. The TCB substitutes capture-avoidantly, renaming
binders when needed. `forallIntro` requires its variable to be absent from the
LHS assumptions. Terms compare alpha-equivalently in memory; their serialized
bound names and CIDs can still differ. Metadata is erased by term decoding,
while declaration identity remains its authenticated CID.

Equality uses `args`, an ordered list of at least two same-typed terms. A proved
class supports `eqSelect { premise, left, right }`; symmetry reverses the class,
and transitivity/replacement use first/last endpoints. Application has `fn`,
`arg` and a checked `ty` annotation. `all` contains Boolean `args` and may be empty.
Every multi-premise rule retains a common alpha-equivalent LHS; the reported
syntax comes from the first premise. The playground carries an identical LHS
on every step.

Replacement paths use `fn`/`arg`, integer conjunction/equality indices, `lhs`/
`rhs` for two-member equalities, or `base`/`step`/`count` for a recursor. Paths
into binders are refused. This avoids silently treating a free equation as
valid underneath a new binder.

## Definitions and primitive computation

Natural literals contain canonical unsigned magnitude bytes, not JSON machine
integers. Zero uses empty bytes. This debugging term denotes the natural three:

```json
{"$type":"vc.cov.tm#natLit","value":{"$bytes":"Aw"}}
```

`lambda { var, body }`, `succ { arg }` and
`natrec { base, step, count }` are the computational primitives. The recursor
step must have type `Nat → A → A` for the base's type `A`. Addition, multiplication
and powers are closed definitions constructed by the untrusted
[covalence-math-nat](../math/nat/README.md) library and installed through the
same definition API available to WASM components. No trusted `natOp` exists.

The certificates `defElim`, `betaReduce` and `natrecReduce` each accept
`{ term, lhs? }` and prove one checked reduction while preserving the supplied
Boolean assumptions (`all []` by default). A nonzero recursor reduces to
`step (n−1) (natrec base step (n−1))`; zero reduces to its base. This lets userspace
construct symbolic power-unfolding proofs from ordinary primitive steps.

`natReduce { term, lhs? }` generically normalizes a Nat term through checked
closed definitions, beta, successor and recursion. The result is computed by
the TCB and cannot be supplied by the caller. Structural affine-recursion
acceleration supports arbitrary-precision arithmetic efficiently, without
trusting an operator's name or CID. `termReduce` provides the same generic
reduction for other types. Work, recursion depth and output allocation remain
bounded execution profiles; they do not turn naturals into machine words.

Certificate replay caps uncached recursive depth at 256. Missing blocks,
unsupported records, forged annotations, invalid arguments, mixed assumptions
and claimed caller results cannot issue a theorem. Tests exercise these
boundaries, capture avoidance, alpha-equivalence, definition replay, one-step
primitive reductions and arithmetic beyond 64 bits.

This slice has not been formally verified. Checked choice/epsilon, theorem-level
type instantiation, explicit constant schemes and conservative monomorphic
subtype `abs`/`rep` laws and general parameterized typedefs are implemented.
The primitive Nat/List induction basis supports universal list proofs; a
conservative infinity/recursion foundation, subtype-defined Nat/List and indexed
representations remain later work.

Follow-up design: [identifier spelling](https://github.com/hiloopai/covalence/issues/351), [HOL foundation](https://github.com/hiloopai/covalence/issues/352), and [subtype/bundled definitions](https://github.com/hiloopai/covalence/issues/353).


`KernelSession::with_limits` takes `KernelLimits`: the syntax and reduction
profiles, maximum certificate depth 256, 100,000 uncached nodes per replay,
and 16 MiB authenticated blocks. Judgment reporting also checks both sequent
sides before building the canonical value. By default it allows 100,000 term,
type, and binder-variable occurrences and 16 MiB of variable-length payload.
Shared syntax counts at each occurrence. Exceeding either bound or the DRISL
container depth returns `Error::Limit` before the proof enters the cache.
Only the replayed root's judgment is built; intermediate steps check the same
bounds with `Sequent::check_limits`. Terms that a session decodes from
certificates and from `term` share one `ConstantCache`: a constant they
reference is authenticated and decoded once, and later references are charged
the same decoding budget without reading the store again. The cache keeps
constants loaded by refused certificates too, up to a bounded total of decoded
nodes. Definitions the session creates, and the scheme a `defIntro` step
introduces, are still decoded directly.
These are execution budgets, and cached opaque
theorems retain their authority independently of the profile. New HOL certificate
tags replay every premise before invoking the corresponding checked rule.
`typeInst` carries an explicit map of type substitutions. `subtypeAbsRep` and
`subtypeRepAbs` carry a predicate, closed witness term, and replayable nonemptiness
premise; descriptor bytes and claimed sequents cannot replace the premise.

`KernelSession::new_basic_type_definition(name, &nonemptiness_proof)` replays an
actual assumption-free `P t` theorem and lets the TCB infer the term-closed
predicate, representation type and sorted predicate parameters. The witness may
contain free term variables and witness-only type variables. New
`typedefAbsRep`/`typedefRepAbs` certificates carry only `name` and the replayable
`premise`; they reconstruct the witness-independent descriptor and qualified
abs/rep scheme declarations. Their complete laws are
`forall x:T. abs (rep x) = x` and
`forall y:S. P y = (rep (abs y) = y)`. The membership condition is retained.
Polymorphic predicate constants must use explicit schemes; historical fixed-CID
compatibility constants keep their type-instantiation guard. This restriction
does not apply to witness-only constants. The strict monomorphic subtype API and
Byte/Nonzero identities are preserved.

See [the pinned HOL Light contract](../tcb/kernel/typedef.md) and the
[untrusted Rust examples and sixteen exact native/WASM laws](../math/hol/README.md).
Descriptors and declarations are reconstructible output data; missing checked
nonemptiness or required constant-body bytes still makes fresh replay fail.

[Parameterized syntax and compact lists](../tcb/kernel/DATATYPES.md) specify
opaque operator names, arities and explicit type arguments. `define` also
accepts a checked `def#schemeTerm` record with exactly declared parameters;
legacy closed definitions retain their hidden-type-variable guard.
`listInd` takes `var`, `head`, `tail`, `predicate`, `base` and `step`; `natInd`
uses an `index` eigenvariable. Both replay the exact base and nested
`all[Gamma, IH]` step and check eigenvariable freshness before discharging IH.
`listReduce` and `packedExpand` compute their own equalities under the configured
profile; returned or asserted RHS data cannot replace these checks. The default
list output limit is one million elements. Literal len/index avoid cons expansion.

## Benchmark

`examples/replay_bench.rs` checks the certificate streams of the
`covalence-math-hol` libraries, replays their theorems in fresh sessions, and
submits mutated certificates, tighter limits, a missing block and tampered
bytes. It prints timings and a digest of every acceptance and rejection; two
builds that print the same digest accept and reject the same inputs.

```sh
cargo run --release -p covalence-kernel --example replay_bench -- --differential
```

`--differential` also compares each certificate with uncached decoding and
with materialized judgments, and `--outcomes FILE` writes the lines for a diff.
