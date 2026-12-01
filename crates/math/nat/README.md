# Standard content-addressed arithmetic and logic

`covalence-math-nat` builds untrusted ordinary terms and proof certificates. The
kernel checks their types, closed definitions and inference. A public Rust name,
CID, successful callback or authenticated DASL value never grants theorem truth.
The crate has no native kernel or WASM-host dependency in production.

```text
add a b = natrec a (λi r. succ r) b
mul a b = natrec 0 (λi r. add a r) b
exp a b = natrec 1 (λi r. mul a r) b
pred n  = natrec 0 (λi r. i) n
sub a b = natrec a (λi r. pred r) b
zero? n = natrec true (λi r. false) n
```

`natrec base step 0 = base`, and
`natrec base step (succ n) = step n (natrec base step n)`. Subtraction saturates
at zero, and `exp 0 0 = 1`. Builders use readable variable names; canonical
closed-definition identity normalizes bound variables independently of their
display spelling. Free variables and types retain their exact identities.

Division is a slow, total bounded search:

```text
div a b = if zero?(b) then 0 else
  natrec 0 (λi q. if zero?(sub (mul b (succ q)) a) then succ q else q) a
```

For positive `b`, each step advances the quotient when `b * (q + 1) <= a`.
The search runs `a` steps; `div a 0 = 0`. This definition uses the checked
conditional primitive directly. There is
no arithmetic oracle or trusted quotient annotation. Execution limits can
reject computations independently of these total mathematical semantics. All
concrete examples, including `7 div 3 = 2` and `7 div 0 = 0`, run within the
default reduction profile. The `2^256` example also works with defaults through
the existing structural affine-recursion acceleration.

Boolean functions use the HOL equality definitions:

```text
and p q = all[p,q]
imp p q = eq[all[p,q],p]
not p   = imp p false
or p q  = not (and (not p) (not q))
```

`BoolDefinitions` also installs `if_bool` and `if_nat`, separate closed
monomorphic definitions `λp x y. if p then x else y`. The underlying primitive
checks a Bool condition and matching branch types. Checked content-addressed
constant schemes now identify a scheme CID and ordered type arguments. These
fixed monomorphic wrappers retain their existing identities; a generic
epsilon-defined conditional scheme and its derived branch equations remain
follow-up work.

```rust,ignore
use covalence_math_nat::{Nat, StandardDefinitions, literal};
let standard = StandardDefinitions::install(|body| {
    session.define_json(body).map(|cid| cid.to_string())
})?;
let expression = standard.div(&literal(&Nat::from(7_u8)), &literal(&Nat::from(3_u8)));
// Submit a checked term-reduction certificate; the checker computes the answer.
```

`NatDefinitions::install` retains the original three-definition installation
order. `BoolDefinitions::install` installs the six logical and conditional
constants. `StandardDefinitions::install` installs all thirteen definitions in
dependency order. Every installer receives a serialized body rather than a
claimed definition record or equation, and compares each returned CID with the
precomputed identity. `InstallError<E>` distinguishes callback errors from
invalid or changed identities, and stops before submitting dependent bodies.
Rust proof guests can map it to their ABI's string error with `error.to_string()`.
The public symbol fields remain untrusted: changing an operator's symbol changes
what the checking kernel computes, rather than selecting a trusted name.

`literal(&Nat)` encodes canonical magnitude bytes in the DASL debugging format,
using unpadded standard base64. Zero is
`{"$type":"vc.cov.tm#natLit","value":{"$bytes":""}}`; 256 uses `"AQA"`.
No machine-sized JSON number or decimal string substitutes for canonical bytes.
`variable("x")` builds a typed free natural variable. Binding, substitution and
all result annotations are checked by the kernel.

The `special` module contains checked-in BLAKE3/DRISL identities declared with
`special_cid!`. Each declaration states its explicit canonical DASL Value RHS
and generates a test comparing codec, hash, digest and full CID. Definitions may
refer to earlier constants. Positional `b""` literals supply exactly 32 pinned
digest bytes to a const-capable CID constructor. Production uses real const CIDs
and const arrays; it never hashes or parses to discover a precomputed identity.
Changes to canonical Values require an explicit identity review.
`special::value` normalizes each complete term independently, including each
term field of an ordinary definition, scheme or subtype descriptor. This uses
the same capture-safe syntax helper as the checker; it supplies no Fact authority.

The domains are distinct:

- `BOOL_CID` and `NAT_CID` address type Values.
- `TRUE_CID`, `FALSE_CID`, and entries of `NAT_LITERAL_CIDS` address terms.
- `*_DEF_CID` addresses `def#term { body: ... }`; `*_TM_CID` addresses its typed
  constant syntax. The latter is neither the body nor the definition wrapper.
- `NAT_LITERAL_CIDS` contains 257 literal term IDs for inclusive range 0..=256.
- `POWERS_OF_TWO_CIDS` contains 257 application term IDs `exp 2 i`, inclusive
  range 0..=256. These are expressions, rather than their reduced literals.
- A certificate/proof CID addresses a replayable inference node; a
  sequent/judgment CID addresses the statement it proves. Neither domain is
  assigned authority by this registry. Different proofs may share a sequent.

To review regeneration offline, run
`cargo run --offline -p covalence-math-nat --example regenerate_special` and
inspect the generated declarations before replacing `src/special_generated.rs`.
Pass `-- nat-literals` or `-- powers-of-two` to regenerate the compact indexed
data files `src/nat_literal_cids.rs` and `src/powers_of_two_cids.rs`. Each mode
computes dependency identities in order; it is not part of production installation.
Tests additionally check every explicit canonical RHS, decode every literal and
exponent application, compare checked definition/constant identities, compute
`2^0`, `2^8` and `2^256`,
and exercise subtraction, division, zero-test, all Boolean truth tables and both
monomorphic conditionals.

The original shared Rust proof procedures remain usable through native or WIT
callbacks:

```rust,ignore
let add_zero = arithmetic.prove_add_zero(host::infer)?;
let mul_zero = arithmetic.prove_mul_zero(host::infer)?;
let pow_zero = arithmetic.prove_pow_zero(host::infer)?;
```

These submit two checked certificates each: natural reduction on an open
expression with variable `n` and zero, followed by universal introduction.
They prove assumption-free `∀n. add n 0 = n`, `∀n. mul n 0 = 0`, and
`∀n. exp n 0 = 1` for the installed definitions. The checker computes every
result, and modified public symbols determine the actual inferred sequent.

A first conservative natural subtype procedure is also available:

```rust,ignore
let nonzero = standard.prove_nonzero_subtype(host::infer)?;
```

It uses the closed predicate `P = λn. (zero?(n) = false)` and witness one.
Checked reduction, symmetry, truth and equality modus ponens prove the exact
assumption-free theorem `|- P 1`; two subsequent certificates request the
subtype's `abs(rep x) = x` law and the conditional representation law
`P n = (rep(abs n) = n)`. Both returned proof IDs replay from a fresh store,
and an assumed nonemptiness proof, wrong witness or authenticated judgment CID
cannot provide the witness authority. The descriptor contains only the source
type, predicate and witness term, so it does not depend on its own abs/rep
records or on the particular nonemptiness proof.

This is a nonzero subtype of current builtin Nat. Constructing the natural
numbers themselves from an infinite base type, proving induction and defining
a recursor for that subtype remain subsequent foundation work.
