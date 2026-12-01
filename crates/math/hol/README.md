# HOL proof procedures

`Hol` is an untrusted certificate writer. Its callback is shared by native
execution and the multi-result Rust `hol.wasm` procedure. Every returned proof
CID must be authenticated and replayed by the host. Names, JSON judgments,
component success and an index CID grant no theorem authority.

Implication is `all[p,q] = p`; negation is implication to literal false;
disjunction is `not(all[not p,not q])`. These match the standard closed Boolean
definition bodies. Exact ordered, nested assumptions remain visible. The
library derives implication introduction with deduction antisymmetry and
elimination with equality modus ponens plus conjunction projection. Its
propositional procedure emits explicit Bool case splits and checked literal
computations. It has no trusted tautology oracle.

The builtin-Bool prototype basis explicitly includes truth introduction,
Boolean exhaustiveness, literal conjunction/equality/conditional computation,
equality modus ponens and deduction antisymmetry. Exhaustiveness is classical:
the variable must be absent from the common context and both literal instances
must already be checked. Functional extensionality explicitly identifies
functions from equal applications at a variable fresh for both functions and
the context. Hilbert epsilon has the checked witness rule
`Gamma |- P[w/x]` implies `Gamma |- P[(epsilon x. P)/x]`; epsilon has no
computational reduction. Neither rule silently discards assumptions.

`run_library` returns identity, conjunction swap, equality symmetry and
transitivity, implication introduction and elimination, universal
specialization and generalization, application/lambda congruence,
extensionality, choice witness, type instantiation, modus ponens, double
negation, de Morgan and excluded middle. Equality, quantification, congruence,
extensionality, choice and type-instantiation entries are concrete examples of
kernel primitives, not newly proved general metatheorems. Implication,
conjunction swap and the propositional examples are derived procedures.

The fixed infinity basis now supports a separate ordinary typedef-derived Nat.
`nat_foundation::run_nat_foundation_library` derives thirteen named laws:
choice-derived Ind successor injectivity and omitted zero, least-predicate
membership/closure/leastness, abs/rep laws, zero/successor defining equations,
constructor injectivity/distinctness, and full induction. The representation is
`N i = forall P. (P z and forall j. P j implies P(s j)) implies P i`;
the actual checked `N(z)` witness establishes nonemptiness. All exported
statements use the authenticated new type and constructor declarations.

[`nat-foundation-theorems.json`](nat-foundation-theorems.json) maps each name to
separate judgment and replayable proof CIDs. The native writer and a fresh
`KernelSession::foundation` independently check all full judgments, refusing
primitive Nat/List syntax and rules even through loaded definitions. Basis
facts and ordinary syntax dependencies must be imported explicitly; neither a
statement nor a theorem index grants Fact authority. See the sealed
[basis contract](../../tcb/kernel/foundation.md).

Generic recursion existence and uniqueness are now derived through a least
inductive graph, Nat induction, and checked choice. The epsilon-selected
recursor has argument order `base:A`, `step:A -> Nat -> A`, `index:Nat`; the
step receives the preceding result before its index. Its polymorphic zero and
successor equations are separately exported by
`nat_foundation::recursion::run_recursion_library`, and replay independently
with primitive semantics disabled. The installed ordinary recursor definition
is `bafyr4ibj4sbhumfzqu5kmwydxdie4e3qp32nr53sxqiafxbdl3yhnj56ci`.

The ordinary polymorphic iterator has argument order `iter n f x`, with
`n:Nat`, `f:A -> A`, and `x:A`. Its definition delegates to the new recursor
with an index-ignoring step. `iter_zero`, `iter_succ`, `iter_one`,
`iter_identity`, `iter_fixed_point`, and generic `iter_fusion` are checked and
independently replayed with foundation admission. Fusion keeps the exact
commuting premise `forall a. h(f a)=g(h a)` for `h:A -> B`. Definition and
typed A/Bool/new-Nat instance CIDs are separate pinned Value domains.
The iterator definition is
`bafyr4ihofywrk33vgbgri6npmfauojfxxrswnnnffnn4znheihdl5sayte`.

The shared `nat_foundation::library::run_nat_library` stream exports 53 named
results. [`nat-theorems.json`](nat-theorems.json) and the compile-time
`library::THEOREM_CIDS` table distinguish every full judgment from its replayable
certificate; `theorem_identity(name)` retrieves that immutable pair. Arithmetic
defines addition, multiplication and exponentiation through the iterator, with
checked commutativity, associativity, distributivity and constructor equations.
All eight standard iterator laws include generic addition/multiplication and
their function forms. Native fresh foundation-only replay checks these full
statements, including Boolean type instances.

`KernelSession::nat_conversion` uses exact typed definition identities and four
proved universal constructor laws to emit ordinary addition/multiplication
certificates. Arguments are bounded unary constructor terms over the new Nat.
Fresh replay needs no planner or registry. Primitive packed numerals have no
implicit meaning for this type; compact representation contracts remain pending.

`list_foundation` defines an actual unary List typedef over the graph space
`Nat -> A -> Bool`. Its direct least predicate has a proved empty witness and
derived induction. The constructor stream proves empty/cons graph equations,
constructor injectivity and distinctness, with fresh foundation-only replay.
Generic List recursion and operations are subsequent checkpoints.
The existing primitive Nat/List libraries remain a separate prototype API.
Type instantiation avoids binder capture; changing a constant type without a
checked polymorphic scheme is rejected.

Canonical wire terms rename bound variables by lexical depth while avoiding
free-variable capture. Preferred in-memory names remain available for display.
Closed alpha-equivalent definitions share the intended canonical identity;
raw differently encoded bytes retain their own authenticated addresses. The
shared syntax normalizer validates no types or proofs.
## General polymorphic type definitions

`Hol::new_basic_type_definition(name, nonempty_proof)` requests two independent
checked certificates from an actual assumption-free theorem `|- P t`. The
kernel infers both terms and the sorted constructor parameters. `P : S -> Bool`
must be closed in term variables; `t : S` may contain free term variables and
extra type variables. Parameters come from the whole predicate, including
hidden binder annotations, actual constant-instance type arguments and loaded
definition bodies. Witness-only parameters are excluded. This is ordinary
polymorphic HOL, with no higher-kinded or dependent type feature.

The logical checks follow HOL Light's
[`new_basic_type_definition`](https://github.com/jrh13/hol-light/blob/233b83c3202370e03c54de2bd090e4d34f677e91/fusion.ml#L617),
pinned at commit `233b83c3202370e03c54de2bd090e4d34f677e91` (lines 617–639 in
that snapshot). Covalence uses immutable nominal descriptor identities instead
of a global mutable theory name table, deterministic abs/rep role declarations,
and universally quantified closures of HOL Light's two free-variable laws:

```text
|- forall x:T[A...]. abs (rep x) = x
|- forall y:S. P y = (rep (abs y) = y)
```

The second equality characterizes membership. The rule does not assert
representation-after-abstraction identity on every source value. Byte and
Nonzero retain their older strict monomorphic subtype rule and separately pinned identities.
General typedefs add a separate descriptor and certificate path.

A new descriptor has exactly `name`, `params`, and `predicate`. The explicit
`name` is a **nominal declaration identity**, not a display label: changing it
can define a distinct type over the same predicate. Repeating the same full
descriptor is idempotent. Neither the witness term nor its certificate enters
the descriptor, abs/rep declaration or law judgment CIDs. Different checked
witnesses and proof histories can therefore prove the same laws with different
proof CIDs. A descriptor, raw CID, statement, successful callback or index entry
cannot establish a law; every law certificate replays its nonemptiness proof.

For example, this descriptor defines a unary copy of `A`; its type constructor
CID is `bafyr4ihnraewlkvi7ntpqpmwhdsajwvlrfyhrfp5yfi5hzetqzti6rlzzu`:

```json
{
  "$type": "vc.cov.def#typedef",
  "name": "Copy",
  "params": ["A"],
  "predicate": {
    "$type": "vc.cov.tm#lambda",
    "var": {"$type":"vc.cov.tm#var","name":"_b0","ty":{"$type":"vc.cov.ty#var","name":"A"}},
    "body": {"$type":"vc.cov.tm#all","args":[]}
  }
}
```

The empty conjunction above expresses true. A free witness `w:A` is legal.
Given an already checked proof CID of this exact predicate applied to `w`,
the reusable writer is:

```rust,ignore
use covalence_math_hol::Hol;

let mut infer = |certificate: &str| {
    session.submit_json(certificate).map(|r| r.proof.to_string())
};
let laws = Hol::new(&mut infer).new_basic_type_definition("Copy", &nonempty)?;
// These strings are proof claims until the receiving host replays both.
let abs_rep = session.replay(&laws.abs_rep.parse()?)?;
let rep_abs = session.replay(&laws.rep_abs.parse()?)?;
```

[`examples/typedef.rs`](examples/typedef.rs) runs the complete native example:

```sh
cargo run -p covalence-math-hol --example typedef
```

`typedef::run_typedef_library` is the same Rust certificate writer used by
`hol.wasm`'s `typedefs` mode. It returns sixteen named results, with both full
laws for each of these cases:

| Result prefix | Definition or instantiation |
| --- | --- |
| `copy` | Unary `Copy A` with predicate `lambda r:A. true` and free witness `w:A` |
| `function_copy` | `FunctionCopy A B`, representation `A -> B`, free witness `f:A -> B` |
| `hidden_copy` | Representation `A -> B`, predicate `lambda r:A->B. forall z:C. z=z`, witness `(lambda e:D. f) e` with free `f,e`; parameters are exactly `A,B,C` |
| `copy_bool` | `Copy Bool` |
| `function_copy_merged` | `A=B=Nat` |
| `hidden_copy_merged` | `A=B=C=Nat` |
| `hidden_copy_nested` | `A=Copy Nat`, `B=FunctionCopy Bool Nat`, `C=Copy Bool` |
| `hidden_copy_staged` | `A/B/C -> E/F/G -> Nat`, with exactly the direct merged judgment CIDs |

Each prefix has `_abs_rep` and `_rep_abs` entries. Exact full proof and judgment
addresses are pinned separately in [`typedef-theorems.json`](typedef-theorems.json).
Its canonical index CID is
`bafyr4iezyessf4k64sg4bnoiubtbngi3zp3fbzavkhrlczk4wyn6hw4txa`.
The index itself grants no theorem authority. The host authenticates and checks
every returned proof before exposing a result index. Fixed descriptors and
their dependent abs/rep schemes have precomputed CID/hash assertion tests;
production never hashes a fixture to discover its purported fixed identity.
The explicit offline `regenerate_typedefs` example prints the assertion inputs
with `--declarations`, regenerates the index by checked native execution, or
prints its hash with `--index-cid`.

## Migrating a legacy defined predicate

An old `def#term` constant has a fixed CID and a fixed type. A predicate
containing such a legacy constant with type variables cannot support uniform
law instantiation, so the general typedef rule rejects it. Fully monomorphic
legacy constants remain legal in predicates; legacy constants in the witness
do not restrict the predicate's parameters. Existing definition identities are
preserved.

For a **defined** legacy predicate `Pold : A -> Bool` whose authenticated body
has no remaining polymorphic legacy constants, an ordinary userspace proof can
migrate to a new explicit scheme. Nested legacy dependencies require their own
checked conversion or unfolding first:

1. Authenticate and load the closed body of `Pold` from its definition.
2. Define `schemeTerm { params:["A"], body:<that body> }`, creating a new CID.
   The scheme spells the body itself; wrapping the old constant would retain
   the fixed polymorphic constant and still fail uniform admission.
3. Check `deltaOld : Pold = body`, `deltaNew : Pnew[A] = body`, and their
   transitive composition `Pold = Pnew[A]` through equality symmetry/transitivity.
4. Use application congruence at the witness and equality modus ponens to
   transport the already checked `|- Pold w` to `|- Pnew[A] w`.
5. Invoke `Hol::new_basic_type_definition` on that transported proof. Its new
   descriptor references the explicit scheme, and both laws instantiate to Nat.

[`examples/typedef_migration.rs`](examples/typedef_migration.rs) executes this
recipe; its integration test verifies all four full sequents in a fresh CAS
and rejects replay when either required predicate definition is absent:

```sh
cargo run -p covalence-math-hol --example typedef_migration
```

This separate example leaves the sixteen-result canonical index unchanged.
Opaque legacy declarations have no body to unfold; aliasing those declarations
requires a later checked bridge and is not implemented by this migration.

## Proof-producing totalized subtypes

`Hol::total_subtype(name, predicate, source)` writes ordinary checked proofs for
`T_P = lambda r:S. P r or not(E_P)`, with
`E_P = not(forall x:S. not(P x))`. It proves the exact assumption-free
`T_P (epsilon x:S. P x)` and feeds that certificate to the unchanged
`new_basic_type_definition`. A caller supplies no nonemptiness theorem or
emptiness decision. `source` is an untrusted annotation checked by applications;
the native `KernelSession::total_subtype(name, &predicate)` facade infers it from
the checked predicate type and returns the checked descriptor, type, abs/rep
handles, and replayed proof receipts.

The procedure proves choice under the exact hypothetical context
`all[all[], P x]`, discharges and quantifies it, and uses ordinary contraposition
and classical Boolean case certificates to prove totalization. Compound
quantified propositions are arguments to checked universal specialization of
proved fresh Boolean-atom formulas. They are never primitive case variables or
inputs to an arbitrary predicate evaluator. The witness, descriptor, JSON
statement and result index convey no theorem authority without replay.

```rust,ignore
let predicate = session.term(&Value::from_json(r#"{
  "$type":"vc.cov.tm#lambda",
  "var":{"$type":"vc.cov.tm#var","name":"r",
         "ty":{"$type":"vc.cov.ty#var","name":"A"}},
  "body":{"$type":"vc.cov.tm#boolLit","value":false}
}"#)?)?;
let result = session.total_subtype("EmptyA", &predicate)?;
// result.definition contains the checked nominal descriptor, type, abs and rep.
// result.laws contains replayed receipts for the derived laws below.
```

The native [totalized example](examples/totalized.rs) passes this strict debugging
input to `KernelSession::total_subtype_json`; the request invokes the userspace
wrapper through the existing term parser:

```json
{
  "$type": "vc.cov.request#totalSubtype",
  "name": "NativeEmpty",
  "predicate": {
    "$type": "vc.cov.tm#lambda",
    "var": {"$type":"vc.cov.tm#var", "name":"r",
            "ty":{"$type":"vc.cov.ty#var", "name":"A"}},
    "body": {"$type":"vc.cov.tm#boolLit", "value":false}
  }
}
```

For `R x = rep(abs x)`, composition `f;g` means first `f`, then `g`.
`Hol::total_subtype_laws` emits the following certificates; every quantified
statement includes its full binder type, and the two contextual branches retain
their exact nested contexts:

| Result suffix | Exact mathematical statement | Context |
| --- | --- | --- |
| `abs_rep` | `forall a:T. abs(rep a)=a` | `all[]` |
| `characteristic` | `forall y:S. T_P y=(R y=y)` | `all[]` |
| `target_composite` | `(lambda a:T. abs(rep a))=(lambda a:T. a)` | `all[]` |
| `fixed_iff_totalized` | `forall v:S. (R v=v)=T_P v` | `all[]` |
| `projection_idempotent` | `forall v:S. R(R v)=R v` | `all[]` |
| `projection_composite` | `(lambda v:S. R(R v))=(lambda v:S. R v)` | `all[]` |
| `image_totalized` | `forall a:T. T_P(rep a)` | `all[]` |
| `empty_source_identity` | `forall v:S. R v=v` | `all[all[], not(E_P)]` |
| `empty_composite_identity` | `(lambda v:S. R v)=(lambda v:S. v)` | `all[all[], not(E_P)]` |
| `inhabited_predicate` | `forall v:S. T_P v=P v` | `all[all[], E_P]` |
| `inhabited_image` | `forall a:T. P(rep a)` | `all[all[], E_P]` |
| `inhabited_characteristic` | `forall v:S. P v=(R v=v)` | `all[all[], E_P]` |
| `pointwise_fixed` | `forall v:S. P v implies R v=v` | `all[]` |

Pointwise original membership suffices for a fixed point. Nonemptiness of a
proper predicate does not prove global source identity. The ordinary typedef
laws prove idempotence and image membership by specialization and application
congruence, without extra logical assumptions.

`totalized::run_totalized_library` and `hol.wasm`'s `totalized` mode return 125
named results. They cover empty and universally true predicates over generic
`A`, the proper Boolean predicate `lambda r:Bool. r`, and a hidden-parameter
predicate over `A -> B` with `forall z:C. z=z` in its body. Additional merged,
nested and staged instantiations preserve exact full judgment identities. The
empty example proves assumption-free source and target composite identities
and original-image nonmembership. The proper Boolean example proves
`not(R false=false)` as well as original-image membership. Two universally
quantified `Q:A->Bool` results expose reusable choice/nonemptiness principles
without attempting a typedef from an open predicate.

The pinned [result index](totalized-theorems.json) has CID
`bafyr4ia7pu3i6ugoifhfvydiiqi6crkagkk44hv7qtnv54ygzbdivhyzou`.
Descriptor, declaration, term and witness identities are independently pinned
with canonical Value hash assertions; production uses const CIDs from pinned 32-byte literals. The
explicit offline `regenerate_totalized` example supports `--declarations`,
`--terms`, and `--index-cid`.

```sh
cargo run -p covalence-math-hol --example totalized
cargo run -p covalence-wasm-runtime --example totalized_index
```

Totalization defines a new exact predicate identity and nominal type. Predicate
equivalence establishes no nominal type equality. All affected prototype pins and indices are regenerated when canonical term
Values change; previously stored immutable bytes are never repointed. Uniform
scheme admission and the checked legacy migration contract above still apply
to every original predicate dependency. Open predicates and illicit constant
type changes fail through existing checked rules.

The Ind-derived Nat and parameterized List checkpoints are checked separately
above. Derived List recursion/operations and efficient representation contracts
remain continuing work.

## Datatype source declarations

The proposed [DASL datatype schema](datatype-schema.md) separates source groups
and constructor handles from generated HOL definitions and checked laws. It
includes single, parameterized and mutual examples and reserves coinductive
support for a later generator. Source provenance is metadata, never proof
authority. The [opaque-reference contract](../../tcb/kernel/opaque-types.md)
explains ordinary reasoning without fetching typedef descriptors.
