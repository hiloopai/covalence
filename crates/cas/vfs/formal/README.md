# A Lean model of the delta laws

[`FsDeltaLaws.lean`](FsDeltaLaws.lean) models the laws of
[`../SPEC.md`](../SPEC.md), section 9, and proves them at two levels. It is
plain Lean 4 with no imports. Use the toolchain pinned in
`prototypes/cas-provider-laws/lean-toolchain`:

```sh
lean crates/cas/vfs/formal/FsDeltaLaws.lean
```

This formalization is original work under the repository license.

The file has no `sorry` and adds no axiom. It ends with `#print axioms` for
the main theorems, which depend only on `propext`, `Quot.sound` and, where
equality of whole trees is decided, `Classical.choice`.

## What is modelled

1. **Pointwise.** A tree is its path view: a function from paths to optional
   observations. A delta records writes at the changed paths. Each write contains the new observation, which is absent for a removal.
2. **Structured.** A tree is a directory of named nodes, each a leaf or a
   directory. A delta is what the format stores, in two forms: a nested
   *change set*, which follows the recursion of section 8.3 of the
   specification (per name: nothing, a removal, a replacement by a whole
   node, or, between two directories, a nested change set), and the *change
   map* of section 8.2, keyed by path, on which section 8.4 states its
   checks.
3. **Refinement.** A change set denotes a pointwise delta on path views.
   Applying it commutes with taking path views, and the canonical changes
   denote exactly the pointwise delta between the two path views.

## What is proved, and what is only tested

For each law the table gives the theorem at the pointwise level, then for
change sets, then, where there is one, for change maps.

| Law (section 9) | Proved in the model | Tested on encoded trees |
| --- | --- | --- |
| 1. Replay | `reconstruct`; `applyChanges_changes`; `changeMap_changes_canonical` with `applyMap_changeMap_changes` | `tests/laws.rs`, `tests/golden.rs` |
| 2. Identity | `between_identical`; `changes_self`; `changeMap_changes_self` | `tests/laws.rs`, `tests/golden.rs` |
| 3. Successive snapshots | `incremental_replay`; `applyChanges_successive` | `tests/laws.rs` |
| 4. Revert | `replay_reversal`; `applyChanges_revert` | `tests/laws.rs`, `tests/golden.rs` |
| 5. Composition | `materialize_overlay`, `overlay_assoc`, `normalize_overlay_between`; `composeChanges_changes` with `denote_composeChanges` | `tests/laws.rs`, `tests/delta.rs`, `tests/golden.rs` |
| 6. Canonicity | `view_injective`: trees with equal path views are equal, for abstract trees only | `tests/laws.rs`, `tests/tree.rs`: equal roots, for encoded trees |
| 7. Uniqueness | `canonical_unique`; `canonicalChanges_unique`; `canonicalMap_unique` | `tests/laws.rs`, `tests/invalid.rs`: a change map that replay accepts is the one `diff` writes |

Proved in the model as well:

- **The checks of section 8.4 accept exactly the change maps that section 8.3
  produces** (`canonicalMap_iff`), and the canonical changes pass them
  (`changes_canonical`).
- **No edit lies below a replaced or removed entry** (`changeMap_prefixFree`).
- **Refinement.** Applying a change set and taking the path view is taking
  the path view and applying the pointwise delta the change set denotes
  (`view_applyChanges`); that delta has no redundant edit
  (`denote_canonical`); for the canonical changes it is the pointwise delta
  between the two path views (`denote_changes`, `view_applyChanges_changes`).
- **What one edit of a change map denotes** on path views: `denote_of_key`,
  `denote_of_no_key`, `denote_remove`, `denote_remove_self`,
  `denote_set_self`.

## What is not modelled

The model stops at abstract trees. These are covered by tests only:

- **Encoding.** Names and their rules, path keys and their order, DRISL,
  Prolly maps and their boundary rule, file chunking, CIDs and hashing. That
  an encoded tree has the path view of the model is tested by walking
  generated trees (`tests/laws.rs`); that the bytes are the specified ones is
  tested against the golden fixtures and an independent implementation
  (`tests/golden`).
- **That equal abstract trees have equal roots.** This needs the encoding to
  be a function of the tree, which the tests check by building one tree in
  many ways, and that distinct trees get distinct roots, which rests on
  BLAKE3. In the model, equality of nodes stands for equality of roots.
- **That the implementation's replay accepts exactly the canonical change
  maps.** The model proves the two descriptions agree; `tests/invalid.rs`,
  `tests/laws.rs` and `tests/regression.rs` test that the implementation
  enforces them. The checks of the delta record (profile, basis root, result
  root) are not modelled.
- **Files.** A file is an opaque leaf: chunking, manifests, flat CIDs and
  edits are tested (`tests/file.rs`), not modelled.
- **Failures.** Missing or malformed blocks, and I/O.

In the model a directory is a function from names to entries, so it need not
be finite, and equality of nodes is decided classically. No law depends on
finiteness. Section 8.3 visits names in order; in the model a change set is a
function of the name, and order plays no part.
