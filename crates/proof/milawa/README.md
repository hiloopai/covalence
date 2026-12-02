# Milawa reflective proof checking

Check Milawa-style proofs against content-addressed, levelled worlds, and
certify each move of the checker to a more capable level.

[Milawa](https://www.cs.utexas.edu/~jared/milawa/Web/) is a theorem prover
whose proof checker starts small and grows in eleven levels. At each `SWITCH`
the current checker must accept a proof that the next checker is faithful to
it. [Jitawa](https://www.cl.cam.ac.uk/~mom22/jitawa/) is a verified Lisp
runtime for it. This crate is a clean-room Rust implementation of that
architecture. It contains no ACL2, Milawa or Jitawa source and needs none to
run.

Terms used here:

- A content-addressed store (CAS) keeps blocks under names computed from
  their bytes.
- A [content identifier (CID)](https://dasl.ing/cid.html) names a block by
  its hash and codec. This crate uses BLAKE3.
- [DASL](https://dasl.ing/) is the data model of structured blocks, and
  [DRISL](https://dasl.ing/drisl.html) is their deterministic encoding.

```rust
use covalence_cas_car::CarLimits;
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;
use covalence_proof_milawa::{
    ProofAction, ProofActionOutcome, build_worlds, export_witness_car, ingest,
    replay_from_witness_car, run_proof_action,
};

let cas = MemoryCas::default().into_dyn();
let corpus = ingest(cas.clone(), "
    (DEFUN P1 (X) (CONSP X))
    (DEFUN P2 (X) (P1 X))
    (SWITCH 2 P2 (CERTIFY-CHECKER P1 P2 (DEFINITION (PEQUAL* (P2 X) (P1 X)))))")?;
let worlds = build_worlds(cas.clone(), &corpus, "P1", |level| 1000 * u64::from(level))?;
let (level1, level2) = (worlds[0].0, worlds[1].0);

// The level 1 checker certifies the switch to level 2.
let action = ProofAction::Promote { next: level2 };
let result = run_proof_action(cas.clone(), level1, &action)?;
let ProofActionOutcome::Accepted { dependencies, .. } = &result.outcome else {
    panic!("rejected");
};

// The blocks it read, alone, reproduce the outcome in an empty store.
let car = export_witness_car(&*cas, &[level1], dependencies, CarLimits::default())?;
let replay = replay_from_witness_car(&car, level1, &action, CarLimits::default())?;
assert!(replay.reproduces(&result));
# Ok::<(), covalence_proof_milawa::Error>(())
```

## Syntax arenas

`SyntaxArena` holds S-expressions as a hash-consed DAG of 12-byte
`SyntaxNode`s with dense `u32` IDs. A cons names two earlier nodes, so shared
subterms are stored once, and equal terms have equal IDs. `Reader` reads Lisp
text straight into an arena, including `#n=` and `#n#` sharing. An
`ImportRef` node names the root of another stored arena by CID.

`NodeId` is zero-based, as in the corpus records, and `OneBasedNodeId`
converts to and from it with checked arithmetic.

## Corpus records

The crate reads and writes the records of the
[Milawa corpus prototype](../../../prototypes/milawa-corpus/README.md), with
the same bytes:

- `vc.cov.milawa.arena.v1`: one packed arena, with sorted symbol, atom and
  import tables;
- `vc.cov.milawa.event.v1`: an event's arena, head symbol and declared name;
- `vc.cov.milawa.slice.v1`, `vc.cov.milawa.world.v1` and
  `vc.cov.milawa.checkpoint.v1`: each level's events and cumulative maps;
- `vc.cov.milawa.corpus.v1`: the levels, and typed sets of event, theorem
  and switch keys (kinds `milawa.event.v1`, `milawa.theorem.v1` and
  `milawa.switch.v1`).

`ingest` and `CorpusBuilder` build a corpus; `CorpusManifest::load` reads one.

## Declarations and worlds

`declaration` turns a `DEFINE`, `VERIFY`, `SKOLEM` or kernel `AXIOM` event
into a `vc.cov.milawa.decl.v1` record. Its term is a Covalence term wire value
in canonical binder spelling, from `covalence_lib_term::canonicalize`. So
alpha-equivalent declarations, under any names, share one CID.

`build_worlds` stores one `WorldCheckpoint` (`vc.cov.milawa.epoch.v1`) per
level. Each checkpoint links:

- a Prolly map from declaration names to declaration records, cumulative
  through the level, without earlier theorems about functions it rebinds;
- the corpus's events map and the slices so far;
- the level's `CheckerEpoch` (`vc.cov.milawa.checker.v1`);
- the previous world and the switch that opened the level.

`diff_dependency_cone` compares two worlds with `Map::diff_iter`. It reports
added, modified and removed names. It also reports every declaration that
calls a changed name, transitively, and every declaration a changed one needs.

## Checking

A proof is an appeal `(method conclusion subproofs extras)` over formulas
`(PEQUAL* a b)`, `(PNOT* f)` and `(POR* f g)`. Terms are variables, `(QUOTE
x)`, function calls and `((LAMBDA (x ...) body) a ...)`. Level 1 has the kernel
rules: axiom and theorem citation, definition expansion, the propositional
schema, reflexivity, expansion, contraction, associativity, cut,
instantiation, beta reduction and evaluation of primitives. Later levels add
derived rules:

| Level | Adds |
| --- | --- |
| 2 | `REWRITE` with an equation |
| 3 | `TRANSITIVITY` |
| 4 | `SYMMETRY` |
| 5 | `MODUS-PONENS` |
| 6 | `CONGRUENCE` |
| 7 | `COMMUTATIVITY` |
| 8 | `THEOREM-INSTANCE` |

Each epoch has a gas budget. Every step, node visited and declaration read
costs gas, deterministically. Shared subproofs are checked once.

`run_proof_action` runs one `ProofAction` with the epoch a world pins:

- `Verify` checks a `VERIFY` event of that level. Its proof may cite only
  theorems of earlier levels that this level has not removed, so proofs
  cannot cite each other in a cycle.
- `Promote` checks the next level's world and switch. The world must be
  exactly what `build_worlds` derives from the corpus: the same events,
  slices and switch, and the declarations rebuilt from the level's events.
  Every `VERIFY` of this level must then check, so that no theorem is
  cited before its proof is. The switch is
  `(SWITCH n+1 B (CERTIFY-CHECKER A B proof))`. `A` must be this epoch's
  builder and `B` a new builder, the next epoch's. The proof must establish
  the fidelity obligation `(PEQUAL* (B X) (A X))`, up to renaming, in this
  world, and may cite any theorem of it.

All reads go through a `Recorder`, which hashes every block against its CID.
The result is one of five outcomes:

- `Corrupt` if a block failed its hash or schema;
- otherwise `Missing` if a block was absent;
- otherwise `GasExhausted` if the budget ran out;
- otherwise `Accepted` or `Rejected`, with the `vc.cov.prover.dependencies.v1`
  record of every block read.

`export_witness_car` writes exactly those blocks to a bounded CARv2 archive.
`replay_from_witness_car` loads only that archive into an empty memory store
and runs the action again. An archive with a block that does not match its
CID fails to load.

`DEFINITION` admits a definition only if its formals are distinct
variables, its body mentions only them, it does not rebind a primitive, and
it does not call itself, directly or through other definitions. Recursive
definitions would need a termination argument, which this checker does not
take. When a level rebinds a function, its world drops the earlier theorems
and axioms that call it, directly or through other functions. A native
`(SWITCH builder)` carries no certificate, so `Promote` rejects it.

The trust base is the installed level 1 world, including its axioms, and
this crate's rules. The rules each level enables are fixed sound rules of
first-order logic with equality, listed above. A certificate binds a
transition to a proof the outgoing checker accepted; it does not prove the
new rules.

## Heap and index

`Heap` is a semi-space heap of `u32` cons cells with a Cheney copying
collector. Collection keeps sharing, compacts live cells and leaves atoms in
place. `BTree` is an in-memory B-tree map with an optional size limit. The
checker uses it to cache declaration lookups. Both follow the textbook
designs used by the BSD-3-Clause CakeML and Jitawa work, written from scratch.
