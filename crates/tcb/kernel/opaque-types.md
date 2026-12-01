# Opaque type references and checked interpretation

Naming a type is independent of fetching or validating its definition. Every
bounded, well-formed `vc.cov.ty#app` record denotes an inhabited opaque HOL type,
even when its operator CID is unavailable, points to unrelated data, or names
a typedef with a malformed or ill-typed predicate.

```json
{
  "$type": "vc.cov.ty#app",
  "op": {"$link": "OPERATOR_CID"},
  "arity": 3,
  "args": [{"$type": "vc.cov.ty#var", "name": "A"}]
}
```

`OPERATOR_CID` is an illustrative placeholder. The arity label and ordered
arguments both participate in nominal identity. This mismatched application
is distinct from the same CID with arity 1, with three arguments, or with
another argument type. It is never repaired, conflated with a shared error
type, or treated as a valid instance of a known datatype. Ordinary type
substitution recursively substitutes its arguments and preserves the label.

The fallback interpretation is an arbitrary inhabited type, not a claimed
subtype of an unspecified representation. Missing network data and execution
limits are operational conditions; they never change mathematical identity.
The decoder still checks the outer wire grammar, representable links, recursive
type syntax and resource budgets. Invalid bytes and negative/excessive arity
labels return diagnostics. This does not totalize ill-typed *term* application:
`Tm::app` still requires a function and an argument of its exact domain type.

## Reasoning without inspecting the descriptor

For `T = App(cid, [A, B, C])`, ordinary HOL inference can establish reflexivity,
use typed variables and functions, instantiate types, or reason conditionally:

```text
h = forall x:T. R x
------------------
h |- R t
```

No operator lookup is needed. Discovering malformed descriptor bytes later
does not invalidate this proof or remove `h`. An assumption about an opaque
type may be true, false, or undecided; descriptor failure alone decides none
of those. Generic theorems about all inhabited types remain available.

Interpretation is a separate inference boundary. A typedef law requires an
actual checked, assumption-free witness theorem and a well-typed closed
predicate. An invalid descriptor, a JSON sequent, or a CID cannot supply that
evidence. Totalized subtype predicates remove the caller's witness obligation
by generating a checked witness internally; malformed predicates acquire no
laws. Builtin interpretation must recognize the complete operator identity,
arity label, argument count and actual types. A malformed List application is
opaque and cannot enter list constructors, induction or evaluation as List.

## Abstraction, representation and reusable theorems

`abs : S -> T` and `rep : T -> S` are separate uniformly polymorphic opaque
constant declarations. Their DASL `vc.cov.def#schemeDecl` records contain
`name`, ordered `params`, and `ty`; their role names are
`typedef:<typedef CID>:abs` and `typedef:<typedef CID>:rep`. A term uses
`vc.cov.tm#const` with the declaration CID in `def`, explicit type arguments
in `tys`, and a checked instantiated `ty` annotation.

Decoding that constant authenticates and validates its *own declaration* and
signature. It does not fetch the typedef referenced by its role name or type
operator. A declaration confers no representation law and cannot delta-reduce.
The conservative typedef inference creates checked theorems:

```text
|- forall x:T. abs (rep x) = x
|- forall y:S. P y = (rep (abs y) = y)
```

Normally a client uses these or higher-level constructor/induction theorems,
without inspecting `P`. Already checked `Thm` values can be composed directly
without a CAS. Loading a theorem by content address into a fresh host requires
checked certificate replay or another explicitly trusted theorem boundary;
an authenticated CAS Fact establishes bytes, not theorem truth. Cold replay
may check the construction's dependencies; later generic inference does not
repeat that construction or fetch an unrelated typedef descriptor.

Host admission policies must preserve this separation: opaque operator links
are names, not transitive semantic dependencies. Audit bodies and descriptors
when an inference actually uses their interpretation. Stable opacity is never
a reason to suppress failed proof checks or grant laws on a best-effort basis.
