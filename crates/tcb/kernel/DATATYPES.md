# Parameterized syntax and compact sequences

`TypeOp` names an opaque type operator by the pair `(CID, arity)`; the arity is
part of nominal identity. `Ty::application` checks the exact ordered argument
count. Naming or decoding that type does not fetch a descriptor, authenticate a
subtype witness, or create a theorem. Arity is bounded at 1024. The reserved
primitive `List` operator has exactly one argument and rejects other arities.
Its descriptor is `{"$type":"vc.cov.typeOp#list","arity":1}`; its checked-in
digest is asserted against this canonical DASL Value in the datatype tests.

Types encode as `vc.cov.ty#app` with `op` (a CID link), `arity`, and `args` (an
ordered list of types). Opaque zero-argument operators and legacy nominal
`vc.cov.ty#const` types remain different syntax identities. Primitive List is a
new datatype basis, not an assertion that a conservative typedef derived it.
Existing conservative subtypes retain the fully monomorphic predicate guard.

Explicit constant schemes use `vc.cov.def#schemeDecl` (`name`, `params`, `ty`)
or `vc.cov.def#schemeTerm` (`params`, `body`). Parameter names are distinct,
nonempty, and must equal exactly the set of type variables in the declaration
or closed body, including internal binder types and transitive loaded bodies.
A term instance retains its definition CID, ordered type arguments, and checked
result type in the existing `vc.cov.tm#const` shape. Loading authenticates the
whole declaration, checks arity, and substitutes the body and type together.
Type substitution renames term binders before previously distinct typed
identities can merge. Each subsequent scheme instantiation starts from the
original authenticated template with the final ordered arguments, preserving
exact body bytes and judgment CIDs on fresh replay, even when parameter types
merge in several stages. Empty parameter lists are supported as explicit
zero-parameter schemes; they still use the scheme loading API. Legacy definitions keep the condition that their body
has no type variables absent from its exposed result type, and legacy
constant instances cannot acquire new type arguments or change their types.

A homogeneous literal is `vc.cov.tm#list` with an explicit `element` type and
DASL `items` list, including an explicitly typed empty list. It is not expanded
to nested cons terms during construction or decoding. Symbolic constructors
use `vc.cov.tm#cons` with checked `head` and `tail` terms. Every literal element
and constructor tail is checked against the precise element type.

`vc.cov.tm#listOp` carries the stable operator name, `element` type, and an
`accumulator` type for folds (null for all other operations):

| Operation | Type |
| --- | --- |
| len | List A → Nat |
| at | List A → Nat → A |
| cat | List A → List A → List A |
| foldl | (B → A → B) → B → List A → B |
| foldr | (A → B → B) → B → List A → B |
| flatten | List (List A) → List A |

Indexing is zero-based. An out-of-range logical value is unspecified; Rust
computation reports failure and issues no bounds-derived theorem. Operator
names, type descriptors and definition addresses supply syntax identities,
not proofs of any equations. Only the checked inference/reduction API creates
sealed theorems.

`Tm::packed_bytes(abs, value)` encodes `vc.cov.tm#bytes` with an authenticated
term interpretation `abs` and packed DASL `value` bytes. The interpretation
must be a closed function `Nat → A`; the resulting type is `List A` and its
sequence meaning is `[abs(octet_0), ..., abs(octet_n)]` in byte order. This
representation retains its buffer without allocating one term per octet.
Decoding bounds the buffer by `DecodeLimits.max_block_bytes`. It preserves the
DASL debug JSON unpadded `$bytes` form. Passing a subtype abstraction here does
not assert any representation law or make out-of-range abstraction a modulo
conversion: the Byte userspace library supplies its checked subtype and
range-valid octets separately.

A CAS storage link is not a list element coercion. Segment loading must
authenticate and decode the linked list term before constructing a typed
nested list or a flatten application. Mathematical term/proof addresses and
any separate segment-storage artifact addresses keep their own domains.

Checked `listInd` and `natInd` use the exact base context `Gamma` and step
context `all[Gamma, IH]`. Their eigenvariables must be distinct and absent from
both the original predicate and Gamma; the target variable is absent from Gamma.
The conclusion retains Gamma. These are explicitly primitive datatype rules,
not theorem names or Boolean/arithmetic decision oracles. The untrusted
[List library](../../math/list/README.md) derives the universal laws from them.

Reduction defaults bound visited work at 50,000, recursive depth at 128, natural
result magnitude at 1,048,576 bits, unaccelerated recursion at 128 iterations,
and constructed lists/packed vectors at 1,000,000 elements. Compact len/index
inspect only necessary literal structure; folding visits each element and
checks function applications. Packed expansion additionally charges one visit
per newly materialized element. Exhaustion supplies no theorem. Beta reduction
can skip unused arguments. Exact typed recursor syntax accelerates affine
iteration, steps discarding the accumulator and repeated saturating
predecessor; no operation CID or display name selects these shortcuts.
