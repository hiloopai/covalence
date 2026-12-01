# DASL datatype declarations: prototype schema v1

This is a source declaration format for an **untrusted proof-producing
generator**, not a new kernel datatype or an inference rule. Store and inspect
declarations independently of whether a supported HOL interpretation exists.
The generator returns ordinary conservative typedefs, constant definitions and
checked theorems. Clients normally use its constructor, cases, induction and
recursion theorems instead of inspecting the generated representation predicate.
The [opaque type contract](../../tcb/kernel/opaque-types.md) applies throughout.

## One group format, staged generator support

Use one acyclic declaration group for single and mutually recursive types:

```json
{
  "$type": "vc.cov.data#group",
  "version": 1,
  "flavor": "inductive",
  "types": [
    {
      "name": "List",
      "params": ["A"],
      "constructors": [
        {"name": "Nil", "fields": []},
        {
          "name": "Cons",
          "fields": [
            {"$type": "vc.cov.ty#var", "name": "A"},
            {
              "$type": "vc.cov.data.ty#local",
              "type": 0,
              "args": [{"$type": "vc.cov.ty#var", "name": "A"}]
            }
          ]
        }
      ]
    }
  ]
}
```

The authored fixtures in [examples/data](examples/data) contain Peano, List,
and mutually recursive Tree/Forest declarations. Their hashes are the hashes
of their canonical DRISL Values, not of JSON text formatting.

- Group: exactly `$type`, `version`, `flavor`, `types`, plus optional metadata.
  `types` is a nonempty ordered DASL list. Version 1 specifies this grammar.
- Member: `name`, ordered `params`, ordered `constructors`. Parameters initially
  have HOL's ordinary type kind. Names and parameter order participate in the
  declaration identity; labels, source locations and documentation belong in
  metadata. Names/parameters are nonempty and distinct in their relevant scope.
- Constructor: `name` and ordered `fields`. A constructor's result is its owning
  member applied to that member's ordered parameters. Field types can contain
  parameter variables, function types and external type applications using the
  existing `vc.cov.ty#var`, `#fun` and `#app` record shapes.
- Local reference: `vc.cov.data.ty#local`, member index `type`, ordered `args`.
  It references a member of this group, not an unborn CID. Arguments use the
  referencing member's parameter scope and must match the referenced member's
  parameter count for compilation. This supports uniform parameter renaming
  across mutual members without treating it as a term-dependent type.

This avoids recursive hash equations: recursive fields use local indices;
only references to already addressed external groups/types use CIDs. Changing
a group changes its source identity and every associated member handle. A
later version may use canonical indexed binders; v1 preserves source names.
Parsing/storing source syntax and validating a supported mathematical
interpretation are separate operations.

Generator stages:

1. Single monomorphic positive inductives, e.g. Peano and finite binary trees.
2. Single parameterized inductives, e.g. List A, Option A and Either A B.
3. Mutual positive inductives, e.g. Tree A / Forest A.
4. Nested inductives and reusable functor witnesses; generate map/fmap and prove
   identity/composition when justified. Higher-kinded parameters, existential
   constructors, indexed/GADT results, constraints and richer kinds need
   explicitly versioned extensions and the appropriate logic/model support.

Start with polynomial constructor fields. Every generated inductive must have
a checked inhabitation proof; prove it automatically from its constructors.
`Bad = Loop Bad` has no finite constructor-generated inhabitant. Totalizing its
empty predicate creates a valid fallback type, but cannot justify the advertised
finite-datatype induction/cases laws. Similarly a negative occurrence such as
`Bad -> Bool` in a recursive field requires a separate justification, not an
unchecked least-fixed-point assertion. Unsupported declarations receive clear
compilation diagnostics while their source data and opaque references remain
available. General Haskell bottom/laziness is a separate semantic workstream.

## Individually addressable declarations and constructors

The group is already content-addressed. Give each member and constructor a
separate small handle Value, without introducing cycles:

```json
{"$type":"vc.cov.data#type","group":{"$link":"GROUP_CID"},"index":0}
```

```json
{"$type":"vc.cov.data#constructor","group":{"$link":"GROUP_CID"},"type":0,"index":1}
```

`GROUP_CID` is a placeholder in these illustrative records. Querying a handle
loads its authenticated group and checks the indices. The **source member CID**,
**source constructor CID**, **HOL typedef CID**, **HOL constructor definition
CID**, **instantiated term CID**, **judgment CID** and **certificate CID** name
different Values and must not be conflated.

For example, Cons's source handle is `(group, type=0, index=1)`. Its generated
HOL definition separately has type `A -> List A -> List A`. The source handle
itself carries no constructor equations or theorem authority.

## Implementation and theorem catalogue

A separate `vc.cov.data#implementation` record links the source group, generator
component CID, ordinary HOL results and named theorem receipts. Suggested v1
fields are `version`, `source`, `generator`, `types`. Each ordered type entry
contains `source` (member handle CID), `typedef`, `constructors` (source/definition
pairs), and `laws`. Each law contains both `judgment` and `proof` links, using the
existing proof-index convention. Keep instantiation-specific terms in a
separate optional catalogue rather than pretending they share definition CIDs.

Stable initial law names are `cases`, `induction`, `constructor_injective`,
`constructor_distinct`, `recursion_exists`, `recursion_unique`, and named
`recursor_<constructor>` equations. Constructor-specific laws can be keyed by
source handle CID. Later named capabilities can include `map`, `map_identity`,
`map_composition`, folds, traversal and functor witnesses. A catalogue entry is
untrusted reporting data; clients authenticate and replay the claimed proof
and check its full sequent before accepting the law.

Attach source declaration/member/constructor links and generator provenance to
generated HOL nodes as metadata or through this sidecar catalogue. Metadata
does not become an inference premise or participate in the canonical
mathematical Value. A decorated storage block can have a different raw CID;
do not claim adding metadata leaves arbitrary stored bytes' hashes unchanged.
Nominal mathematical names may be derived deterministically from member handle
CIDs, with human-facing aliases kept separately. State that identity policy
explicitly; provenance links alone do not establish type equivalence.

## Coinductive and Haskell extensions

Reserve `flavor: "coinductive"` for a future generator/model. A v1 inductive-only
generator rejects it explicitly; it must never substitute least-fixed-point
laws. Coinductive implementations will export destructors, observation equations,
corecursion and coinduction/bisimulation laws. Streams, infinite trees and lazy
Haskell structures need an explicit treatment of totality and productivity.

Record Haskell syntax/import provenance in metadata first. A future extended
source schema can preserve `data` versus `newtype`, record fields, fixity,
strictness/unpacking, existential variables, constructor constraints and GADT
result types without pretending the initial HOL compiler handles them. A GHC
Core importer must retain TyCon/DataCon declarations, kinds and coercions in
addition to expression ASTs. See the focused Core work item and the Haskell/HOLω
roadmap (#358). The intended long-term coverage is most ordinary Haskell data
declarations, measured against pinned fixtures; source import coverage and
checked semantic translation coverage are reported separately.
