# Checked list prototype

`List A` is an explicit primitive finite datatype. Its unary type operator has
an opaque CID and ordered type arguments; its name, descriptor, and availability
in a CAS carry no theorem authority. This prototype does not claim that List was
derived by a conservative subtype construction.

The primitive basis consists of compact homogeneous literals (with an explicit
element type for the empty literal), `cons`, six operations, and checked list
induction. `len`, `cat`, `flatten`, `foldl` and `foldr` follow the finite-sequence
recursion equations. A fold's accumulator type may differ from the element
type. `at xs n` is zero-based. In bounds it returns an element of the declared
type; out of bounds the logical operation has an unspecified total result and
the checked evaluator returns an error. A failed bounds or budget check proves
nothing. No unchecked Rust indexing is used for element selection.

`empty` is the ordinary body `[]`; `cons` has the ordinary body
`λx xs. cons x xs`. `singleton` is the ordinary lambda `λx. cons x []`; `map` is
the ordinary lambda `λf xs. foldr (λx ys. cons (f x) ys) [] xs`.
`ListDefinitions::install` submits these four explicit ordered type schemes and
compares the checking callback's results with their precomputed definition
CIDs. Each constant occurrence supplies explicit checked type arguments;
installation does not create a theorem. The inline builders use the identical
bodies and need no definition installation.

`special` pins seventeen canonical Value identities: the constructor descriptor,
`List A`, six primitive operation terms, four scheme definitions and their
generic instantiated constant terms, and the generic typed empty literal.
`EMPTY_DEF_CID` and `CONS_DEF_CID` identify the closed schemes shared by all
element types. `EMPTY_TM_CID` and `CONS_TM_CID` identify their explicit generic
`A` instances. `EMPTY_A_LITERAL_CID` identifies the compact `[] : List A`
literal. Empty literals at `Bool`, `Nat`, and nested List types have different
CIDs because their element types are part of the term. The primitive operation
term CIDs, such as `LEN_TM_CID`, are separate from ordinary definition CIDs.
Production constructs const CIDs from fixed digest bytes; the generated
RHS assertion tests hash the canonical encodings, including references to the
earlier constructor/scheme CIDs. Bound display spelling is normalized before
hashing; free variable identity and explicit type-parameter order remain exact.
`examples/regenerate_special.rs` is an explicit offline
regeneration tool, rather than runtime identity discovery.

`run_library` uses the same untrusted JSON-certificate callback as the HOL
library. It exports eighteen assumption-free sequents with explicit universal
quantifiers:

| Name | Statement |
| --- | --- |
| `nat_add_zero_right` | `∀n. add n 0 = n` |
| `nat_add_succ_right` | `∀n m. add n (succ m) = succ (add n m)` |
| `nat_add_zero_left` | `∀n. add 0 n = n` |
| `nat_add_succ_left` | `∀n m. add (succ n) m = succ (add n m)` |
| `nat_add_assoc` | `∀n m k. add (add n m) k = add n (add m k)` |
| `nat_add_comm` | `∀n m. add n m = add m n` |
| `cat_left_identity` | `∀xs. cat [] xs = xs` |
| `cat_right_identity` | `∀xs. cat xs [] = xs` |
| `cat_assoc` | `∀xs ys zs. cat (cat xs ys) zs = cat xs (cat ys zs)` |
| `len_nil` | `len [] = 0` |
| `len_cat` | `∀xs ys. len (cat xs ys) = add (len xs) (len ys)` |
| `flatten_singleton` | `∀xs. flatten (singleton xs) = xs` |
| `flatten_map_singleton` | `∀xs. flatten (map singleton xs) = xs` |
| `flatten_cat` | `∀xss yss. flatten (cat xss yss) = cat (flatten xss) (flatten yss)` |
| `flatten_assoc` | `∀xsss. flatten (map flatten xsss) = flatten (flatten xsss)` |
| `foldr_cat` | `∀f z xs ys. foldr f z (cat xs ys) = foldr f (foldr f z ys) xs` |
| `foldl_cat` | `∀f xs ys z. foldl f z (cat xs ys) = foldl f (foldl f z xs) ys` |
| `flatten_foldr` | `∀xss. flatten xss = foldr cat [] xss` |

`xs : List A`, `xss : List (List A)` and `xsss : List (List (List A))`.
In the associativity law the map instantiates `flatten : List (List A) → List A`;
the inner flatten on the right instantiates its element parameter to `List A`.
The fold laws quantify an arbitrary `B` accumulator and `A → B → B` or
`B → A → B` step. For foldl the accumulator is quantified inside the induction
predicate, because each recursive step changes it.

These are checked induction proofs, not selected numerical examples or fixture
assumptions. They use beta/primitive recursion reduction, reflexivity,
application congruence, equality transitivity and universal introduction.
Each induction step has exactly the nested context `all[all[], IH]`; checked
induction discharges that hypothesis. The existing addition lambda remains
the RHS for every natural law. Its left identity and successor equation are
proved before the length homomorphism, and its identity/associativity prove
the Nat-side monoid prerequisites.

The pinned exported statements inline the exact addition/singleton/map bodies;
they do not name an installed constant instance. The special-CID hash tests
authenticate those same canonical bodies in the declared definition domains.
Applications using the installed constants can be transported to these bodies
by checked definition unfolding and congruence; the theorem index never relies
on a constant name selecting the intended definition.

`expected_theorems` spells the complete sequents independently of replay.
`theorems.json` pins their certificate and judgment CIDs in separate fields.
The native tests compare all full sequents, pin both addresses, and replay every
result from authenticated certificate blocks in a fresh store. Names and this
index are untrusted until host replay. Resource limits bound computation and
decoding; they do not change the statements. The lists tests also cover compact
10,000-element literals, boundary indexing, malformed element/type annotations,
independent accumulator types, fold order, and scheme installation/instantiation.

Run the standalone API example with:

```sh
cargo run --offline -p covalence-math-list --example lists
```

The example installs the four checked schemes, constructs a singleton using
`definitions.cons(&nat, &item, &definitions.empty(&nat))`, and submits an ordinary
reduction certificate. Each result still needs checked replay when consumed
outside that session.

The primitive datatype and checked schemes are a prototype basis. A conservative
definition of List from a richer infinity/recursion foundation, typeclasses,
HOL-omega, arbitrary Haskell translation and balanced storage trees remain later
work; none is assumed by these eighteen sequents.
