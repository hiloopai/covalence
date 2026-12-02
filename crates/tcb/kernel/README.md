# Covalence trusted kernel

`covalence-tcb-kernel` is the stateless LCF boundary. `Tm` and `Ty` are immutable
`Arc` values with checked constructors; `Var` is a typed named variable.
`TmKind` and `TyKind` are read-only views. Constructing a view cannot construct a
checked term. `Thm` has private fields and no public constructor. Its `.seq()`
accessor returns an immutable `Sequent { lhs, rhs }`. A sequent, receipt or CID
is data and cannot be supplied in place of a theorem.

```rust
use covalence_tcb_kernel::{Thm, Tm, Ty, Var};

let x = Var::new("x", Ty::nat())?;
let reflexive = Thm::refl(&x.term(), None)?;
let universal = reflexive.forall_intro(x)?;
let instance = universal.forall_elim(&Tm::nat(3u8))?;
assert_eq!(instance.seq().lhs, Tm::truth());
# Ok::<(), covalence_tcb_kernel::Error>(())
```

Pure rules use only checked terms and theorems: identity, ordered conjunction
introduction/projection, universal introduction/elimination, equality
reflexivity/symmetry/transitivity/member selection/replacement, beta reduction,
definition unfolding and primitive recursion. The HOL prototype adds truth,
explicit nested weakening and deduction antisymmetry, Boolean equality modus
ponens, checked Boolean cases, application/lambda congruence, functional
extensionality, witness-based epsilon choice, and term/theorem type instantiation.
The [userspace HOL library](../../math/hol/README.md) documents their precise
conditions and distinguishes derived procedures from primitive demonstrations.
Pure inference does not retain or consult a CAS. The same theorem can be carried across session and store boundaries.
`CasError`, `CidError` and `DaslError` name the storage layers' error types.

Storage is explicit per call: `Tm::decode(cas, value)`, `Ty::decode(cas, value)`,
`Tm::constant(cas, cid)`, `Tm::intern(cas)` and `define(cas, closed_body)`.
Checked `get_fact` authenticates the requested digest and relabels its codec;
the kernel separately requires DRISL and its canonical encoding. `intern`
stores data without issuing a theorem. `define` requires a closed, checked body
and returns its constant and assumption-free defining equation. Constants keep
their checked closed body in memory, so substitution and unfolding need no CAS.
Opaque declarations cannot unfold, even when named `add` or `pow`.

Variables are classical HOL pairs `(name, type)`. Named substitution avoids
capture by choosing a fresh binder name. Equality of in-memory terms is alpha
equivalence under typed binders; free variable names remain significant.
`Tm::value()` uses the shared [canonical term spelling](../../lib/term/README.md):
bound variables are renamed by lexical depth, avoiding every free-variable
name, while occurrences resolve to the nearest original typed binder. Therefore
alpha-equivalent terms and canonically encoded closed definitions have the same
Values and CIDs. In-memory terms retain their preferred display names; fresh
decoding may display canonical names. Type-variable names retain their existing
identity, including explicit scheme parameter names.

This encoder does not rewrite authenticated input bytes or create a theorem.
The decoder still checks named syntax, and old CAS blocks keep their original
byte identities. A raw noncanonical definition can therefore retain a distinct
CID; the ordinary `define` and `scheme_definition` encoders emit canonical
bodies. A declaration's CID still determines its nominal identity. Metadata is
erased when decoding mathematical syntax.

Equality contains an ordered `Vec<Tm>` with at least two members of one type.
Its proposition asserts that all members are equal. `eq_select` derives any
pair. Transitivity and replacement use first/last endpoints. Replacement is a
`Tm` method and accepts exact child paths; paths into binders are refused until
a dedicated rule can check the necessary freshness conditions.

Natural literals use the canonical unsigned magnitude bytes from
`covalence-lib-num`: empty bytes denote zero; a leading zero byte is rejected.
There is no machine-integer literal boundary. `succ` and `natrec` are the
primitives. A recursor has a base of type `A`, a step of type `Nat → A → A`, and
a natural count. `natrec_reduce` proves one defining equation. `beta` and
`delta` prove one redex each. The untrusted `covalence-math-nat` library defines
addition, multiplication and exponentiation as closed lambda/recursor terms;
there is no trusted arithmetic-operator enum or name/CID whitelist.

`nat_reduce` computes through beta, checked closed definitions, successor and
primitive recursion. Structural affine-recursion acceleration computes large
additions/multiplications without one successor allocation per unit. It matches
the exact typed step syntax and refuses index-dependent steps for this shortcut.
Generic recursion has a fuel/depth limit; exponentiation bounds output allocation.
These are execution limits, not natural-number semantics. The caller never
supplies the claimed result.

Named type variables and opaque nominal type names are available. `Ty::constant`
checks DASL CID representability only: missing content, a raw codec, or content
that is not a type declaration does not invalidate a nominal name. Naming a
type introduces no representation law. `Symbol` is the shared `SmolStr` alias
for term and type variable names. Alpha equality shortcuts shared pointers only
at the top level, before asymmetric bound-variable contexts exist.

`Tm::instantiate_types` and `Thm::instantiate_types` avoid capture even when
type substitution merges previously distinct same-name typed variables. A
constant whose exposed type or transitive definition body would change is
rejected until an explicit checked generic scheme/type argument API exists.
Both checked definition construction and authenticated definition loading
require every type variable in the complete body to occur
in its exposed result type. Boolean/Nat-result definitions cannot hide type
parameters in internal binders or transitive dependencies. Closed schematic
identity definitions of type `A -> A` satisfy this condition. Active polymorphic
constant instantiation uses the checked explicit `schemeDecl`/`schemeTerm` API;
legacy fixed-CID constants retain their original instantiation guard.
`if` is a checked typed primitive with matching branch types; ordinary Bool/Nat
conditional definitions have distinct special
CIDs. Selection syntax `epsilon x. P` does not compute. From an actual checked
`Gamma |- P[w/x]` theorem, choice derives `Gamma |- P[(epsilon x. P)/x]`.
Functional extensionality requires its argument variable to be absent from the
context and both functions.

[The legacy conservative subtype constructor](subtype.md) checks a closed
monomorphic nonemptiness witness and retains its original identities. The
[general parameterized typedef rule](typedef.md) follows the pinned HOL Light
contract: infer a term-closed predicate from a checked assumption-free `P t`,
allow free witnesses, and sort all predicate type parameters while excluding
witness-only variables. Its descriptor omits both witness and proof; generated
abs/rep schemes have exact quantified representation laws. Polymorphic predicate
constants use explicit schemes; monomorphic legacy constants remain legal.
Descriptors and declarations are acyclic syntax, and storing them gives no truth.
Builtin Nat/natrec and primitive Nat/List induction remain. A conservative
infinity/recursion foundation, subtype-defined Nat/List and indexed
representations are further work.

Execution profiles are explicit. `DecodeLimits` defaults to syntax depth 128,
one million visited nodes and 16 MiB per constant block. `ReductionLimits`
defaults to 50,000 work units, depth 128,128 unaccelerated recursor iterations,
and 1,048,576 natural output bits. `decode_with_limits`, `constant_with_limits`
and `reduce_with_limits` accept caller profiles. DRISL separately enforces its
format nesting limit 126. A limit error is computational failure, never proof
of a proposition. Raising budgets does not change inference side conditions.

`Tm::decode_with_cache` reuses constants and schemes that a `ConstantCache`
has already authenticated and checked, so the cache reads, hashes and decodes
each definition once. Only the kernel adds entries. Each call still charges its
`DecodeLimits` for the cached content, so it succeeds or fails exactly as
uncached decoding would, except that a cached constant is not read from a store
again. A cache is not tied to one store, and it retains a bounded total of
decoded nodes. `Sequent::check_limits` applies the judgment limits without
building the canonical value; a judgment within them always encodes.

Follow-up design: [identifier spelling](https://github.com/hiloopai/covalence/issues/351), [HOL foundation](https://github.com/hiloopai/covalence/issues/352), and [subtype/bundled definitions](https://github.com/hiloopai/covalence/issues/353).
