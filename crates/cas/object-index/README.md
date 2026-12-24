# Scoped object index

This experimental Rust API keeps a mutable object's identity across edits and gives it a short number in each domain that uses it. A content-addressed store (CAS) holds the bytes. A [CID](https://dasl.ing/cid.html) names one immutable version of those bytes. Object and domain IDs wrap a caller-assigned 256-bit GUID. [DASL](https://dasl.ing/) defines the data model. [DRISL](https://dasl.ing/drisl.html) is its deterministic encoding. Local numbers start at one.

- **Scope** (`covalence_cas_trait::ScopeId`) is a store-local CAS lifetime and garbage-collection retention scope.
- **Domain** (`covalence_cas_object_index::DomainId`) is a persistent 256-bit numbering domain for mutable objects.
- **Arena** (`covalence_cas_prolly::Arena`, upcoming `BlobArena` and `FsArena`) is an in-memory `u32`-indexed handle slab over a shared CAS.

```rust
use covalence_cas_memory::MemoryCas;
use covalence_cas_object_index::{DomainId, ObjectId, ObjectIndex};
use covalence_cas_trait::Cas;
use covalence_lib_cid::O256;
use covalence_lib_dasl::Value;

let cas = MemoryCas::default().into_dyn();
let task = ObjectId(O256::from_array([1; 32]));
let repo = DomainId(O256::from_array([2; 32]));
let draft = ObjectIndex::empty(cas.clone())?.put(task, &Value::Null)?;
let (first, local) = draft.attach(repo, task)?;
let edited = first.put(task, &Value::String("done".into()))?;
let old = ObjectIndex::open(cas, first.root())?;
assert_eq!(old.resolve(repo, local)?, Some((task, Value::Null)));
assert_eq!(edited.get(task)?, Some(Value::String("done".into())));
# Ok::<(), covalence_cas_object_index::Error>(())
```

## Snapshot format

The descriptor is a [DRISL](https://dasl.ing/drisl.html) map with three fields. `$type` is `vc.cov.object-index.v1`. `objects` and `names` are links to persistent Prolly maps. The primary `objects` map has 32-byte object IDs as keys and links to ordinary [DASL](https://dasl.ing/) values as entries. `objects_root()` supports equality and map differences independently of local numbering.

The auxiliary `names` map has three kinds of row. Keys start with the 32 domain-ID bytes. Tag byte 0 with an empty suffix records the highest allocated number. Tag 1 with a number suffix yields the object ID. Tag 2 with an object-ID suffix yields that object's number. Numbers use eight unsigned big-endian bytes in keys and byte-string values. All content links, both map roots and map child links are native DASL links traversable from the version descriptor. IDs and local numbers are byte strings. Object content uses raw or DRISL CIDs with BLAKE3 or SHA-256. Reading a raw binding through the value API returns a byte string.

`attach` allocates in a derived snapshot and preserves aliases in that lineage. `slot_for` performs the reverse lookup without allocating. Numbers can differ across domains. Repeating an attachment in the same state returns the same root and number. `put` sets the current value and retains earlier immutable versions wherever their roots are retained. A present null has the ordinary CID of the encoded null value. An unknown object or slot yields `Ok(None)` on lookup. A missing linked block, failed store read, or malformed encountered record yields an error.

A caller publishing a head must compare the expected head generation and publish the entire candidate root atomically. Two forks can independently allocate the same next number to different objects. Only expose a new canonical number after that publish is acknowledged. A losing writer replays the attachment on the winning state by object ID. A provisional handle is meaningful when paired with its source snapshot. Retrying a detached edit on the same root and inputs produces the same result. This prototype implements append-only object identities and local membership.

Snapshots with at least one relation use `vc.cov.object-index.v2`, which adds a `relations` Prolly-map link. Each key is the source ID's 32 bytes followed by the target ID's 32 bytes, and each value is a DRISL/BLAKE3 payload link. Relations are directed. Endpoints are identities, not numbers, and need not be bound in this dataset. Empty relation maps are represented by v1 snapshots; adding a relation does not change the primary object root.

A relation lookup checks the backing store for each node it follows, even for an absent pair or a node already decoded in a locally derived snapshot.

## Generalized commits

The history layer stores a DRISL/BLAKE3 map with exactly four fields:

- `$type`: `vc.cov.commit.v1`.
- `state`: a link to an application state descriptor, here the snapshot above.
- `parents`: direct commit links, first parent first, in caller-supplied order. The list is empty for a root. The codec does not sort or deduplicate it.
- `metadata`: any DASL value. Links here are also part of the closure.

`Commit::open` checks the header without following links. `ObjectIndex::admit_history` checks the object-index profile, reciprocal rows, counters and reachable bytes with block, byte and row limits. It requires a store already scoped to an authorized caller. It is not a retention receipt and does not validate application-specific payloads or enforce that a head's next state preserves a previous assignment. The ref authority is separate: it checks the current grant and generation, binds the exact request to its ID, and can acknowledge the new head only after the caller has arranged retention.

## Detached publication

Use [`DetachedPlanBuilder`](plan::DetachedPlanBuilder) with a stable, read-only
[`PlanSource`](plan::PlanSource). Its size lookup must avoid loading block
bytes. A SQLite transaction reader can use `SELECT length(bytes)`. Start from the current commit and generation, or from
generation zero with no head. An existing head requires a positive generation. Stage raw or DRISL blocks, update one or more
object bindings and allocate local numbers. Finish with metadata and any
additional ordered parents. The base commit is the first parent when present.

The plan carries final writes and retained dependencies in full CID byte
order. The history walk includes native links in metadata, payloads and parent
commits. It prefers existing checked backing bytes and discards scratch blocks
outside that closure. Read, byte, scratch write, final write and index work
limits apply during preparation. Scratch accounting includes repeated writes
and intermediate index blocks. Index units count state opens, logical edits and admission
row visits. Size probes and block reads count toward the read limit. The
planner reserves bytes before requesting a block. The same scratch budget
bounds encoding of object payloads, commit metadata, index descriptors and
Prolly nodes before they are hashed or queued for storage.

Run [`DetachedPlan::validate`](plan::DetachedPlan::validate) inside the caller's
publication transaction using its current head and generation. Validation
checks the original commit closure directly against the transaction. It also
checks staged bytes and verifies the proposed closure. Raw and DRISL SHA-256
imports keep their full CIDs. The caller installs the writes, updates its application
rows and head, and commits or rolls back the transaction. The plan APIs are
available with retention disabled and use no SQLite dependency in that build.

## Portable citations

[`EntityRef`](citation::EntityRef) carries a 32-byte mutable identity and an
optional profile. A native DASL link carries an immutable CID.
[`AtCutCitation`](citation::AtCutCitation) names the commit, object and value
CID of one asserted binding. [`AliasCitation`](citation::AliasCitation) resolves
a domain-local number at a chosen commit.

[`verify_binding`](citation::verify_binding) checks the index lookup against
the asserted full CID. [`verify_binding_with_value`](citation::verify_binding_with_value)
also checks the payload codec and bytes, distinguishes explicit null from
absence and dispatches typed records to a supported schema. A null payload
fails a required typed profile. Publication
conflicts come from the caller's authority.

## Assemblies and evidence

An [`AssemblyProfile`](assembly::AssemblyProfile) specifies a versioned type,
identity fields, and each role's membership, cardinality and child profiles.
Ordered roles and repeated sequences preserve position and multiplicity.
Keyed roles sort byte-string keys, sets sort full CID bytes, and multisets
pair sorted full CIDs with positive counts. Use
[`select_child`](assembly::select_child) with the role's selector.

[`ByteVerified`](assembly::ByteVerified) checks a block's digest and DRISL
encoding. [`verify_children`](assembly::verify_children) then checks the
assembly's structure and the local schema of each direct child.
[`verify_parent_claim`](assembly::verify_parent_claim) checks the exact root,
profile, rule identity, rule version and context cut, then checks the evidence
blocks and any supplied child claims before it evaluates the application's
parent rule. A parent can refer to a verified child claim by its canonical
CID. The parent rule declares which local child rule instances it trusts. An [`ObservationLaw`](assembly::ObservationLaw) can certify equivalence
for a named observation while preserving each layout's original CID.

## Three-way merge

`Commit::merge` takes a pinned base, two ordered parent CIDs and a policy CID. It proves that the supplied base is reachable from both parents (counting a commit as its own ancestor). It neither discovers a merge base nor requires the newest common ancestor. Use locally built or validated inputs. Equal Prolly subtree CIDs are skipped, not revalidated. The bounds on commit headers and changed rows are not read or byte bounds; use a scoped store for those. The result is a detached commit, never an update to a ref.

- For a binding on which both sides agree, take their binding. If only one differs from the base, take that side's binding. These decisions compare links, not payload bytes.
- Otherwise, a rule from the policy decides. `manual` records a conflict. `fields` applies the same three-way comparison to the union of top-level DASL map fields. It treats an absent base row as an empty map, not a present null. A non-map operand, an absent side, or an incompatible field change conflicts the whole row. For conflicts and pending rows, the draft retains the first parent's binding, including absence.
- Alias membership is append-only. Keep the first parent's assignments and replay differing assignments from the second parent in domain and original-number order. Reuse a number already assigned to the same object in the first parent; otherwise append after the current counter. Report every changed second-parent number with its domain and object ID. A second-parent number remains meaningful at that parent's snapshot, including across successive merges. Reversing parent order can change both the state and the commit CID.

`PolicyMap::store` writes a `vc.cov.merge-policy.v1` record: `$type`, a Prolly map link `objects` containing 32-byte object IDs and rule strings, and the rule strings `object_default` and `relation_default`. Rule strings are `manual` or `fields`. Relation pairs use the relation default. Policy selection is explicit and does not read wall clocks or caller metadata.

The commit keeps the generalized v1 header and uses metadata `$type: vc.cov.object-merge.v1`. `base` and `policy` are native links, `policy_version` is integer `1`. `conflicts` contains rows with `key` (a list of one ID for an object, two for a relation) and `inputs` (base, first, second as links or null for absence). `pending` contains rows with `key` and sorted, unique `missing` payload links. `remaps` contains `arena`, `object`, `from` and `to`, using the index's ID and number encodings. Lists are always present, even when empty; changed bindings are ordered by object key, then relation key.

A missing payload needed by the selected rule produces a pending row. A concurrent delete/edit conflict needs no payload reads, and a checked non-map operand decides incompatibility even if another operand was missing. Missing ancestry needed to establish the base, or missing state, policy or index structure needed to compute the merge, stops the attempt and names a missing block; it does not invent a state. Failed or corrupt reads are errors, not pending rows. The merge does not prove closure completeness. A pending draft can be recomputed from the same pinned inputs once the missing blocks arrive. Do not publish drafts with unresolved rows as resolved data, or use them as new merge inputs. A caller resolving conflicts can write a subsequent ordinary commit with its explicit choices. Before any head update, check the required closure and arrange retention separately.

## Shared numbering head

`SharedHead` serves many writers that number objects on one shared head,
for example a busy repository domain. It gives the same numbers as attaching
each object in turn and publishing every successor, in the order the writers
took its lock. That lock admits writers first come, first served, and only
covers reserving a number in memory. One waiting writer then rewrites the
index once for all waiting reservations, stores the new blocks through the
caller's `GroupStore` and publishes the successor as one generation.

- Numbers in each domain stay dense, and an object keeps its first number,
  including when several writers attach it at once.
- A bound number is never assigned again. A domain whose stored counter is
  below one of its bound numbers, which only a damaged or foreign index has,
  is refused with `Error::InconsistentCounter`. Each group also checks all of
  its numbers against the published head before anything is stored.
- `attach` returns only after the store has accepted the group and its head
  is published. A failed group fails every later reservation as well and
  publishes nothing; retrying renumbers from the published head.
- `publish` installs a successor built elsewhere only if the generation is
  unchanged and no group is pending. Attach a losing writer's objects again
  to get their committed numbers.
- The head keeps its reservations in memory until no writer is active. The
  store decides whether to record each head durably; after a crash, open a
  new `SharedHead` from the last recorded head.

The [`ArenaGroupCommit`](../../../prototypes/cas-provider-laws/ArenaGroupCommit.lean)
model proves that reserved numbers equal those of one-at-a-time publication,
under any interleaving of reservations and group commits. Its scripted case
is replayed by `tests/shared_head.rs`, which also kills a worker process
during SQLite group commits and checks every acknowledged number afterwards.
The model also covers reopened heads whose counter disagrees with their
bindings: `acked_never_rebound` proves that no acknowledged number is ever
rebound, from any stored head.

## Local domain authority

Enable the `retention` feature to use `DomainServer`. A new database generates
a random domain ID and persists it before serving requests. Reopening the same
database preserves its ID and numbering. A database restored as the same
logical server keeps that identity. To create an independent server, open a
fresh database and copy the closures it should serve.

- A publication replaces the named head and its own retention claim in one
  generation-checked transaction. A request identifier replays the original
  result when all inputs match. Heads follow the contract of
  [`covalence-cas-refs`](../refs/README.md), so a name has 1 to 256 bytes.
- A server-local number identifies the same object in any named snapshot that
  contains it. Retiring the number leaves a permanent tombstone. The retired
  number stops resolving across all snapshots. The snapshot bytes and aliases
  embedded in immutable index snapshots remain intact.
- A job, snapshot, backup or reader retains its own checked closure. Release
  removes only that claim. Names cannot be reused within a claim kind after
  release, so a late release cannot remove a subsequent claim.
- Collection checks all active claims in the same transaction as deletion.
  A reachable block keeps a verified copy. To move a closure, replicate it,
  then collect its old copies. Each deletion checks an alternative copy
  against its CID before removing a reachable copy.

Copy, publish and per-copy collection each commit atomically with SQLite's
write-ahead log and full synchronization. All locations in a database share
one failure domain. A backup claim protects the named closure from collection
on that server. Independent backup, restore and media-failure testing require
a separate store. The API is for trusted local callers. The application owns
authentication and the lifecycle of durable reader claims. Copy supports
BLAKE3 raw and DRISL blocks and checks native DRISL links within the supplied
block and byte limits. This does not validate the semantics of arbitrary
application payloads.
