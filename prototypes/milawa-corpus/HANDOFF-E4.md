# E4 Reflective Checker Handoff

E3 pins the syntax, candidate promotion and closed world of each Milawa
epoch. The record fields and byte encodings are specified in
[README.md](README.md). See
[`src/e4_iface.rs`](src/e4_iface.rs) for the Rust contract.

## Reading a pinned world

- Use `CorpusReader::epoch` with the corpus CID and level to obtain a
  `LevelEpoch` and its `WorldCheckpoint`. The provided implementation runs
  on `Arc<dyn Cas>`. Use `verify_corpus` to validate an untrusted corpus as
  a whole.
- Resolve declarations with `CorpusReader::declaration` against the selected
  Prolly root. Use `CorpusReader::event` and `Event::fields` to identify the
  claim and proof nodes. Pin the arena via `Arena::cid` and use
  `DenseArenaView` to follow u32 operands. Follow an import via its arena
  CID and then use that arena's root and local indices.
- Use `Map::diff_iter` between pinned declaration roots to identify
  additions or replacements. For history replay, obtain source-order
  scheduling from the external export or a separately pinned schedule.
  The slice's event-key order provides deterministic membership.

## Stage files and epochs

Upstream stage files do not align with corpus levels. Each `levelN.events`
ends with the SWITCH into level N. The earlier events in that file are checked
by the level N−1 checker, including the proof that the level N checker is
sound. `user.events` is checked by the level 11 checker. A schedule built
from the stage files must follow these rules. See
[README.md](README.md#stage-files-and-levels) for the mapping and the
`ingest-dir` layout checks.

## Checking and promotion

The E4 request pins the checker, corpus, closed world and action. Record every
block supplied through the CAS adapter across the action, including Prolly
nodes and blocks read through an import. A successful action reports
`ProofActionOutcome::Accepted(DependencyManifest)`. Store the manifest in
`vc.cov.prover.dependencies.v1`. It has the prover's `commit` and `state`
pins, ordered `resolved` triples of a 32-byte object ID, record CID and raw
text CID, `sources` in checker consumption order, and `blocks` in unique
binary CID order. E4 supplies the commit, state and object identities under
the prover's namespaces. A false proof yields `Rejected`. An unavailable
block, invalid hash or encoding, and exhausted budget yield `Missing`,
`Corrupt`, and `GasExhausted` respectively.

Bind each transition to an `EpochPromotionClaim` containing the corpus,
adjacent closed checkpoint CIDs, destination switch event, current and
candidate checker identities, and the certificate arena and node. For a
native `(SWITCH checker)`, locate the associated checker-installation
`VERIFY` in the preceding world and pin its proof witness. For an explicit
numeric switch, use its inline certificate. Validate the destination
checkpoint and enforce that the switch, the candidate checker and the
witness agree with the claimed transition. Replay the witness with the
outgoing checker and its pinned world. Only acceptance for these exact inputs
authorizes the successor checker. A rejection, missing input, corruption or
gas failure leaves the active checker unchanged. This is the
`checker_moves_only_by_certified_promotion` rule that the E4 bridge must
enforce.

## E2, A2 and E5

When E2 (`silmaril-lean`) lands, implement an adapter to its Lean checker
model, one-based dense arenas, WASM checker interface, and CAS trace archive.
Translate E3's zero-based IDs to one-based IDs with checked arithmetic.
Keep imports arena-local until their CIDs have been checked and bind the
translation and trace to the original corpus, arena and checker CIDs.

A2 brings the experimental CAS arenas and Lean BLAKE3 work into the shared
CAS baseline. Use its checked block and arena types at the adapter boundary.
E4 still supplies the Milawa/Jitawa translation, certificate semantics, gas
accounting and promotion authority.

For E5, expose the validated packed arenas and a bounded import lookup to
the pooled micro-WASM runner. A checker can walk u32 nodes, meter visits,
and share decoded arenas keyed by CID across proof actions. Supply only
the pinned world and required imports through host handles, and record
those reads in the same dependency format. E5 can cache compiled modules
by CID and memoize a witness by its pinned input identities. The host
binds each result to the exact checker and gas budget, and E4 applies the
certified promotion rule to a successor checker delivered through E5.

Keep full upstream exports, the optional replay schedule, and their derived
CAS outside the permissive checkout. Use the synthetic fixture when testing
the adapter and promotion protocol in this workspace.
