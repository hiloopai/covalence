# Pinned proof checks

Check a proof stored in a content-addressed store (CAS) against one immutable dataset version, save exactly what the check read, and reproduce the verdict later from retained blocks. A [CID](https://dasl.ing/cid.html) names immutable bytes. Records are [DASL](https://dasl.ing/) values encoded as [DRISL](https://dasl.ing/drisl.html) with BLAKE3 CIDs; texts are raw BLAKE3 blocks. The dataset is a generalized commit whose state is an [object index](../../cas/object-index/README.md): a Prolly map from stable object IDs to content records. The kernel checks a subset of [Metamath](https://us.metamath.org/downloads/metamath.pdf).

```rust
use covalence_app_prover::{Checker, Outcome, Proof, Text, Theory, check, pin, put_text};
use covalence_cas_memory::MemoryCas;
use covalence_cas_object_index::{Commit, ObjectId, ObjectIndex};
use covalence_cas_trait::Cas;
use covalence_lib_cid::O256;
use covalence_lib_dasl::Value;

let cas = MemoryCas::default().into_dyn();
let grammar = put_text(&*cas, b"$c ( ) -> wff |- $. $v p q $.
    wp $f wff p $. wq $f wff q $. wi $a wff ( p -> q ) $.")?;
let axioms = put_text(&*cas, b"ax-1 $a |- ( p -> ( q -> p ) ) $.")?;
let theory = Theory { name: "k".into(), syntax: grammar, axioms }.store(&*cas)?;
let checker = Checker::current(theory).store(&*cas)?;

let (g, p) = (ObjectId(O256::from_array([1; 32])), ObjectId(O256::from_array([2; 32])));
let text = put_text(&*cas, b"pp $p |- ( p -> ( p -> p ) ) $= wp wp ax-1 $.")?;
let proof = Proof { text, target: "pp".into(), syntax: g, imports: vec![] };
let state = ObjectIndex::empty(cas.clone())?
    .put(g, &Text { syntax: true, text: grammar }.value())?
    .put(p, &proof.value())?;
let commit = Commit { state: state.root(), parents: vec![], metadata: Value::Null }.store(&*cas)?;

let request = pin(cas.clone(), commit, p, checker)?.store(&*cas)?;
let Outcome::Decided { verdict, dependencies, .. } = check(cas.clone(), request)? else {
    unreachable!("every block is present");
};
assert_eq!(verdict.statement.as_deref(), Some("|- ( p -> ( p -> p ) )"));
assert_eq!(dependencies.sources, vec![grammar, axioms, text]);
assert!(dependencies.blocks.contains(&commit));
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Check an offline projection

Use `ArchiveProver` with a checked CAS export whose projection root is a
commit. Include the checker manifest and its closure in the export. The
bridge verifies the pinned receipt and loads its declared blocks under a
live authority and an aggregate byte limit. The issuer-supplied scope must
carry the public label from the pinned receipt. Pinning, checking, and replay
read only those blocks. Generated requests, dependency manifests, and
verdicts live in a separate in-memory store that the input reader cannot
consult. Retrieve a generated block by CID with `ArchiveProver::output`.
A missing required input prevents kernel execution. A correctly hashed
but invalid proof yields a rejected verdict. [Checked export](../../cas/checked/README.md#checked-graph-selection)

```rust,no_run
use std::path::Path;
use std::sync::Arc;
use covalence_app_prover::{ArchiveProver, Outcome};
use covalence_cas_checked::{Authority, Scope};
use covalence_cas_object_index::ObjectId;
use covalence_lib_cid::{Bdasl, Cid};

fn verify(
    path: &Path,
    receipt: Cid<Bdasl>,
    scope: Scope,
    authority: Arc<dyn Authority>,
    object: ObjectId,
    checker: Cid<Bdasl>,
) -> Result<bool, covalence_app_prover::Error> {
    let prover = ArchiveProver::open(path, receipt, scope, authority, 8 * 1024 * 1024)?;
    let (_, outcome) = prover.check(object, checker)?;
    match outcome {
        Outcome::Decided { cid, verdict, .. } => {
            Ok(verdict.accepted && prover.replay(cid)?.reproduced())
        }
        Outcome::Missing { blocks } => Err(covalence_app_prover::Error::Missing { blocks }),
    }
}
```

## Inputs

A `vc.cov.prover.request.v1` record pins a `commit`, the proof `object` ID, the `target` label, the `proof`, `syntax` and `imports` text CIDs, the `theory` record and the `checker` manifest.

- A proof object is `{kind: "mm-proof", text, target, syntax, imports}`. `syntax` and `imports` are object IDs: mutable links that the check resolves in the commit's state. Grammar and library objects are `{kind: "mm-syntax" | "mm-library", text}`.
- A theory (`vc.cov.prover.theory.v1`) links its grammar and axiom texts. A checker manifest (`vc.cov.prover.checker.v1`) has the fields of the self-edit contract's `Manifest`: `code`, `abi`, `theory`, `semantics`, `schema` and an optional `state`.
- `pin` builds a request from what a commit binds now. The check itself never reads a ref, so a verdict depends only on the request and the blocks it names.

## Outcomes

`check` reads the manifest, the theory, the pinned texts, then the commit header, state, map nodes and object records. Each read is checked against its CID.

- **Missing data.** If any block is unavailable, the result is `Outcome::Missing` with every unavailable block found, in read order. The kernel does not run and nothing is stored, whether or not the proof is valid.
- **Corrupt bytes.** A block that does not hash to its CID fails with `Error::Corrupt`.
- **Disagreement.** A manifest with other `code`, `abi`, `semantics` or `schema` fails with `Error::Unsupported`. A pin that differs from the manifest's theory, the theory's grammar, or what the commit binds fails with `Error::Mismatch`.
- **Verdict.** The kernel reads the grammar, the axioms, each library and the proof text. The `vc.cov.prover.verdict.v1` record is `accepted`, with the target's statement including any hypotheses, iff every proof checks and the proof text proves the target; otherwise `rejected`, with the kernel's reason. It links the request, the manifest and the saved dependencies.

The `vc.cov.prover.dependencies.v1` record names the commit and state, each resolved object with its record and text, the kernel's sources in order, and every block the check read: headers, map nodes, records and texts. Those blocks and the request alone reproduce the verdict. `replay` re-checks a stored verdict's request; `Replay::reproduced` holds iff it stores the same verdict CID.

## Kernel

`kernel::Database::load` reads `$c`, `$v`, `$f`, `$e`, `$d`, `$a`, `$p`, `${`, `$}` and comments, with uncompressed proofs, and checks every proof including disjoint-variable conditions. Each source has a role:

- grammar: constants, variables, floating hypotheses (never of typecode `|-`) and `$a` of any typecode except `|-`; no other source declares variables or their types;
- theory: `$a` of typecode `|-`, with hypotheses;
- library and proof: `$p` only.

It refuses includes, compressed or incomplete proofs, non-ASCII bytes, scopes left open at the end of a source, `$e` or `$d` outside a block, and repeated labels. So no source can add a hypothesis to another's theorems. An accepted verdict states any hypothesis or disjoint-variable condition the target keeps, as `|- a & |- b => |- c [disjoint x y]`. The default `Limits` (2²⁰ tokens, 1,024 symbols per expression, 16,384 steps per proof) belong to the kernel identity `KERNEL`; exceeding one is a rejection.

## Storage authority

`Authority` keeps a SQLite block store and, in a separate SQLite file with `synchronous = FULL`, refs, domains and claims. A ref is a data ref or a checker ref, for good.

- `publish` creates and moves data refs. It moves a ref only if its generation is still the one observed, and only to a root whose whole closure is present and checked. It refuses a checker ref with `Error::Protected`, whatever generation it names, also after reopening.
- `install` creates a checker ref at generation 1, once per name: any existing ref of that name, data or checker, is `Error::Stale`. After that, only a certified promotion moves it (see below).
- `domain`, `hold` and `close` scope a job's roots. Closing releases the holds; a hold checks that its domain is open in the same transaction.
- `retain` claims a root under a name and writes a `vc.cov.prover.receipt.v1`: the root, the claim, the store identity, the closure's block and byte counts, and the durability claim. That claim is what a `FULL` WAL checkpoint, run with `synchronous = FULL`, observed: the journal mode, the frames found and the frames copied into the synced database file. The scope is always `single-host`; a receipt promises nothing after loss of that disk or host. Claims are first-writer-wins: the same root under a taken name returns the first receipt, another root is `Error::Claimed`.
- `collect` copies the closures of every ref target, held root, claimed root and receipt into a new store and renames it over the old one. Anything else is reclaimed.

Collection needs the directory to itself. Every open authority, and every handle `cas()` returns, holds the lock file `authority.lock` shared until it is dropped. `collect` takes it exclusively and holds it from staging cleanup through root capture, copy, swap and directory sync; `open` waits meanwhile. Then it reopens the store under a shared lock, waiting for any collection that started meanwhile. So no other handle, in this process or another, can outlive the swap, and no claim can be acknowledged between root capture and swap. While any other handle is open, `collect` fails with `Error::Busy` and changes nothing:

```rust
use covalence_app_prover::{Authority, Error};

let dir = tempfile::tempdir()?;
let mut first = Authority::open(dir.path())?;
let second = Authority::open(dir.path())?;
assert!(matches!(first.collect(), Err(Error::Busy)));
drop(second);
first.collect()?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

Opening the SQLite files directly bypasses the lock.

An authority is bound to the directory it opened, for its whole life:

- `open` resolves the path once, to an absolute path without symlinks, and holds the directory open. A later change of working directory has no effect.
- The lock file, file creation, staging cleanup, swap (`renameat`) and directory sync go through the held directory.
- SQLite opens files by path, and only files that already exist (URI `mode=rw`). Each such open checks before and after that the path names the held directory and that the file there is the same. `retain` (for its checkpoint) and `collect` also check that the block store file is the one the authority opened. `collect` checks again under the exclusive lock, before it reads the old store and before the swap, and the old store must have the authority's identity.
- If the directory was moved, replaced or swapped for a symlink, or its block store file was replaced, those calls fail with `Error::Displaced`. Other operations keep using the files already open.

Each write has one commit point, and every check that can refuse the write runs before it:

| Call | Commit point | After an error before it |
| --- | --- | --- |
| `publish`, `install`, `hold`, `close` | the table transaction | no ref, domain or hold changed |
| `retain` | the claim's insert, after the receipt is durable | no claim recorded; a stored receipt stays as an unreferenced block |
| `collect` | the rename of the new store over the old one | the store unchanged; at most a staging file stays, which the next open or collection removes |

`collect` answers:

- `Ok`: the new store is in place, and the authority reads and writes it.
- `Error::Committed`: the new store is in place, then the directory sync, the reopen or the reopened store's identity check failed. A fresh `open` reads the new store. If the sync failed, the rename may not survive a crash; either store is complete.
- `Error::Failed`: nothing changed, but the authority was failed already, or it refused the collection under the lock and then could not reopen the store.
- Any other error, `Displaced` and `Busy` included: nothing changed, and the authority keeps working.

After `Committed` or `Failed`, the authority fails every later operation except `head` and `claim` with `Error::Failed`. Drop it and open the directory again.

The authority assumes that only cooperating openers rename or replace its directory, its files and the path to them. A check after a path-based open can only see that the path changed meanwhile: SQLite may then have opened, and written to, an existing database where the path led, but it never creates one. A rename that is undone between two checks is not detected. The crate builds on Unix only, through `rustix`.

## Checker edits

`promote` replaces the checker a ref names, observed at a `Head`, with a candidate manifest. It runs `certify`, which reads and checks, then `Certified::apply`, which publishes. It answers the first failure among:

0. `Stale`: no checker ref of that name names exactly the given head, target and generation. Nothing is read, so a stale head outranks every failure below. A caller cannot present a head the authority does not hold, and a data ref never matches.
1. `Missing`: a manifest, theory, text or the certificate is unavailable.
2. `Unbound`: the `vc.cov.prover.certificate.v1` record's `upgrade` link is not the CID of `{before: head, after: candidate}`.
3. `Unsupported`: the head is not this kernel, or the candidate changes anything except adding axioms to the theory over the same grammar.
4. `Rejected`: the head's kernel, reading the grammar, the head's axioms and the certificate text, does not prove every added axiom under its own label with the same hypotheses and conclusion and no extra disjoint-variable condition.
5. `Moved`: the edit was certified, but another promotion moved the ref first. `apply` moves the ref and claims the promotion record `promotion/<upgrade CID>` in one transaction, so nothing is published or claimed.

So a promoted theory proves nothing the trusted one could not. A `Certified` edit can only come from `certify`; `apply` is the only public way to move a checker ref. Changes to the kernel code need a separate argument that this crate does not check.

## Milawa epochs

A Milawa checker ref moves one level at a time, from 1 to 11. Its manifest, `Checker::milawa`, has the [Milawa crate's](../../proof/milawa/README.md) code identity. Its `theory` is the level's checker epoch record and its `state` is the level's world checkpoint. `promote_milawa_epoch` runs `certify_milawa_epoch`, then `Certified::apply`. The certificate (`vc.cov.milawa.certificate.v1`) names the upgrade and the `SWITCH` event that opens the candidate's level. The answer is the first that applies of:

0. `EpochRefusal::Stale`: no checker ref of that name names exactly the given head. Nothing is read.
1. `Missing` or `Corrupt`: a manifest, the certificate, an epoch record or a world is unavailable, or fails its hash or schema.
2. `Unbound`: the certificate's upgrade is not `{before: head, after: candidate}`, for example because it upgrades from another checker.
3. `Unsupported`: a manifest is not a Milawa epoch, the candidate skips a level, its world does not succeed the current one, or the certificate pins another switch.
4. The current level's checker, reading every block through a hashing recorder, checks that the candidate world is the corpus's next level, re-checks every theorem of the current level, and checks the switch's fidelity proof against the current world. A run that finds a block missing or corrupt, or runs out of gas, answers `Missing`, `Corrupt` or `GasExhausted` and stores nothing. A decided run stores its `vc.cov.prover.dependencies.v1` record, a request and a `vc.cov.prover.verdict.v1`. A rejection answers `Rejected` with that verdict.
5. `Certified::apply` then moves the ref and claims `promotion/<upgrade CID>` for the record `{upgrade, certificate, verdict}`, in one transaction, and answers `Promotion::Promoted` with the claim's receipt, or `Promotion::Moved`.

So every move of a Milawa checker ref was accepted by the checker it replaces, for exactly that transition.

## Formal model

[`ProverArena`](../../../prototypes/cas-provider-laws/ProverArena.lean) proves that missing data is reported regardless of pins and kernel, that a verdict depends only on its witness, that collection preserves a retained witness, and that promotion requires the exact binding and a valid certificate, with the precedence above. Its `Refs` section proves that a checker ref moves only by a certified promotion from its exact head, so its target is always reached by certified upgrades. Its `Collection` section proves that, with the lock, no handle is left on a replaced store and every acknowledged claim stays in the store, while the old per-handle check loses a claim. It also proves that a collection refused before the swap changes nothing, that `failed` changes only its own handle, and that `committed` has swapped the store. Its [vectors](../../../prototypes/cas-provider-laws/vectors/prover-arena.json) run against this crate in `tests/vectors.rs`. Hashing, the map traversal, the kernel, SQLite and the OS lock are abstracted.
