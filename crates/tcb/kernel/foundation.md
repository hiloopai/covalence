# Fixed HOL infinity basis

`foundation::IND_TYPE_CID` names one zero-arity inhabited base type. The semantic
basis adds exactly one axiom: there exists an injective endomap on Ind with a
point outside its image:

```text
exists f:Ind->Ind.
  (forall x y:Ind. f x = f y implies x = y)
  and (exists z:Ind. forall x:Ind. not(f x = z))
```

Implication is `all[p,q] = p`; negation is implication to false; existential
quantification is `not(forall x. not(P x))`. This is the usual infinity basis
from [HOL Light nums.ml at 233b83c3202370e03c54de2bd090e4d34f677e91](https://github.com/jrh13/hol-light/blob/233b83c3202370e03c54de2bd090e4d34f677e91/nums.ml),
with non-surjectivity expressed by an explicitly omitted point. Choice,
classical Bool cases, functional extensionality and the ordinary general typedef
rule are the existing HOL basis; no new Nat induction or recursion axiom occurs.

`Thm::infinity` accepts only the pinned axiom CID. It authenticates and compares
the exact axiom and Ind descriptors before producing a sealed theorem. The
`infinity` certificate contains only the required axiom link. There is no
arbitrary axiom operation, caller formula, trusted callback or theorem-index
authority. Explicitly installing the two fixed descriptors creates data only;
fresh replay fails if either fact is absent or corrupt. New canonical Values
have new CIDs; immutable historical bytes are never repointed.

`KernelSession::foundation` fixes an admission profile before cache population.
The ordinary sealed TCB still checks every admitted certificate. The additional
audit denies primitive Nat/List types, literals, operations and inference rules,
including transitive authenticated definition/descriptor bodies. Admitted type
operators are opaque names, independent of descriptor availability or validity.
Only the exact well-shaped primitive List application is denied as a legacy
datatype; malformed applications of its CID remain opaque. A type name's link
is not a semantic dependency and is not fetched during generic reasoning.
Interpretation boundaries still authenticate and check all actually used
definitions and the exact infinity basis. See [opaque types](opaque-types.md).
Every premise certificate is independently audited and checked by replay.
Metadata carries no inference premise. Resource exhaustion returns an error.

`defIntro` is a replayable conservative definition operation over a closed body
and explicit ordered type parameters. It uses the existing checked scheme
definition and delta rules. Its equation grants no new assumption or oracle;
open bodies and incorrect schemes fail ordinary validation.
