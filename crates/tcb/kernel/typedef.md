# Conservative parameterized type definitions

Type naming and type interpretation are separate. See [the opaque-reference
contract](opaque-types.md): ordinary type applications do not fetch this
descriptor, and mismatched applications remain distinct inhabited opaque types.
Only the checked definition operation grants the representation laws below.
Clients normally reuse those checked laws or higher-level datatype theorems,
rather than repeatedly inspecting the defining predicate.

`new_basic_type_definition(cas, name, witness)` follows HOL Light's
[`fusion.ml` at commit `233b83c`](https://github.com/jrh13/hol-light/blob/233b83c3202370e03c54de2bd090e4d34f677e91/fusion.ml#L617-L639).
It checks an actual assumption-free theorem whose conclusion is `P t`. The
predicate `P : S -> Bool` must be closed in term variables. The witness `t : S`
may contain free term variables and extra type variables. The constructor's
parameters are the sorted set of **all type variables in P**, including binder
annotations, actual scheme arguments, and transitive loaded definition bodies.
Witness-only type variables do not become parameters.

For example, let `S = A -> B`, `P = lambda r:S. forall z:C. z=z`, and
`t = (lambda e:D. f) e`, with free `f:S` and `e:D`. A checked `|- P t` gives a
three-parameter constructor `HiddenCopy A B C`. The witness-only `D`, `f`, and
`e` are absent from the descriptor and both representation laws.

The canonical descriptor has exactly these fields:

```json
{
  "$type": "vc.cov.def#typedef",
  "name": "HiddenCopy",
  "params": ["A", "B", "C"],
  "predicate": "<canonical typed DASL Value of P>"
}
```

The quoted placeholder illustrates the shape; actual descriptors contain the
predicate's structured `Tm::value()`. No witness term, witness proof, or redundant
source type occurs in this descriptor. `P` already carries its source type.

`name` is an explicit **nominal declaration identity**, not display metadata.
The same full descriptor is idempotent: different witnesses and proof histories
produce the same type, abs/rep declarations, and law judgments. Another name
produces another nominal type even when its predicate is identical. Predicate
equivalence does not make descriptor CIDs equal. HOL Light instead maintains a
global theory database and rejects repeated declared names; here immutable
descriptor CIDs provide identity without a mutable global naming database.

The descriptor CID names a `TypeOp` of the inferred arity. Applying it to the
ordered parameter variables gives `T`. Separate explicit constant scheme
declarations have names `typedef:<descriptor CID>:abs` and
`typedef:<descriptor CID>:rep`, the same ordered parameters, and types
`S -> T` and `T -> S`. Role names cannot alias one another or another nominal
definition. They remain uninterpreted declarations: delta reduction cannot
invent an implementation or a representation theorem.

From the checked nonemptiness dependency the rule produces exactly:

```text
|- forall x:T. abs (rep x) = x
|- forall y:S. P y = (rep (abs y) = y)
```

These are the explicit universal closures of HOL Light's two open-variable
results. The second law fixes a source value **exactly when** the predicate
holds; there is no unconditional `rep (abs y) = y`. Law binders are pinned as
`x` and `y`. Type instantiation uses the existing capture-avoiding substitution,
including cases where formerly distinct same-name typed binders merge.

The arbitrary opaque type-operator naming API still grants no representation
laws. Descriptor bytes, raw CIDs, claimed sequents, and declaration loading
cannot manufacture `Thm`. Replay must independently check the nonemptiness
certificate before invoking this rule. Every required constant body is loaded
with the existing authenticated, bounded decoder. Exhaustion or missing bytes
does not confer truth.

Polymorphic HOL symbols use explicit `schemeDecl`/`schemeTerm` instances. Legacy
fixed-CID `Const` compatibility terms keep their existing type-instantiation
guard and are not uniformly polymorphic HOL symbols. The general typedef path
rejects a legacy constant anywhere in `P` if its full type-variable set is
nonempty, including exposed types and transitive loaded bodies. This structural
admission check precedes descriptor storage and walks actual instantiated scheme
bodies and every term child. Monomorphic legacy constants remain legal, and
ordinary type variables in other predicate syntax remain fully supported.
The check applies only to `P`: a witness-only legacy symbol carrying an extra
type variable is harmless because the witness disappears from both laws and the
descriptor. Thus this API does not accept literally every old typed compatibility
predicate; callers express polymorphic symbols using explicit schemes, without
silently migrating their fixed identities. The strict
monomorphic `define_subtype` API, descriptor/certificate tags, and Byte/Nonzero
identities remain unchanged. Ordinary parameterized typedefs are supported;
higher-kinded or dependent types are outside this rule.
