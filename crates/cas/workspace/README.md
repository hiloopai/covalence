# covalence-cas-workspace

Writable workspaces over immutable filesystem trees: an ordered local
journal, copy-on-write layers and local snapshots.

A workspace starts from an immutable *origin* tree. Edits go to a local
journal; nothing in the origin changes. A *snapshot* captures the edits at
one cut and produces the complete tree, plus *overlays*: deltas from the
origin, from the previous snapshot, or both, each labelled with its exact
basis. A second machine can mount the full tree, or replay an overlay
against its basis.

Status: experimental. The journal schema carries the version tag
`vc.cov.ws.x1`.

Create a workspace with `Profile::TIMESTAMPS` to include access, modification
and change times in its cuts. Time updates and the journal revision commit
together. Omitting both times makes no edit. A successful edit uses the same
wall-clock sample for change time and any `Now` in the request, even if the
clock moved backward. Revisions, not times, order edits. If an unflushed
write loses its spool bytes, recovery removes its effect on the timestamps
without undoing later assignments that survived. Local timestamp receipts use
`vc.cov.ws.x2.receipt`; source receipts keep their original bytes.

## Terms

- A [CID](https://dasl.ing/cid.html) names bytes by their hash and a codec
  saying how to read them. A content-addressed store (CAS) keeps *blocks*
  under their CIDs; any `covalence-cas-trait` store works.
- Trees, files and deltas are those of `covalence-cas-vfs`: a tree is a
  directory named by the root CID of its Prolly map, read under a *profile*
  that fixes every encoding choice. Every tree and overlay of a workspace
  uses the workspace's profile.
- A *revision* is the workspace's edit counter. Every successful edit, and
  every edit batch, takes the next revision, in one order.
- A *layer* holds the edits made between two cuts. Layer 0 is the *base*:
  the tree of the last committed snapshot.
- A *cut* freezes the active layer at a revision. Edits after it go to the
  successor layer.
- The *previous cursor* names the last committed snapshot's tree and a
  version: 0 at the origin, plus one per committed snapshot.

## Using it

```rust
use covalence_cas_vfs::{Profile, Tree};
use covalence_cas_workspace::{Basis, Durability, Kind, Outcome, ROOT, SnapshotRequest, Store, WorkspaceId};

# fn main() -> Result<(), covalence_cas_workspace::Error> {
let dir = tempfile::tempdir()?;
let store = Store::open(dir.path(), None)?;
let origin = Tree::empty(store.cas().clone(), Profile::CANDIDATE)?.root();
let workspace = store.create(WorkspaceId([7; 16]), Profile::CANDIDATE, origin, true)?;

let file = workspace.create(ROOT, b"hello.txt", Kind::File { executable: false }, None, None)?;
workspace.write(file.ino, 0, b"hello\n")?;

let request = SnapshotRequest { request_id: [1; 16], basis: Basis::Both, durability: Durability::Local };
let Outcome::Committed(receipt) = workspace.snapshot(request)? else { unreachable!() };
let tree = Tree::open(store.cas().clone(), Profile::CANDIDATE, receipt.tree);
assert_eq!(tree.read(&covalence_cas_vfs::Path::parse("hello.txt")?)?, "hello\n");
// The first previous basis is the origin, so both overlays are the same delta.
assert_eq!(receipt.origin, receipt.previous);
// Retrying the request replays its receipt.
assert_eq!(workspace.snapshot(request)?, Outcome::Committed(receipt));
# Ok(())
# }
```

## Layout on disk

A [`Store`] is one directory:

- `blocks.sqlite`: a `covalence-cas-sqlite` block store. Snapshots write
  their blocks here; reads fall through to an optional upstream store that
  holds the origins. Its one extra table, `ws_sync`, is a counter the
  store's durability barrier updates in a fully synced transaction.
- `workspaces/<id>/journal.sqlite`: the journal of one workspace, in
  SQLite's write-ahead log mode.
- `workspaces/<id>/spool/<layer>`: the bytes written in each layer,
  append-only. The journal records each write's offset, length and BLAKE3
  hash.
- `workspaces/<id>/lock`: held exclusively by the process that has the
  workspace open.

## The journal

| Table | Holds |
| --- | --- |
| `ws_state` | Writer fence, revision, active layer, previous cursor (tree and version), next inode number, last synced revision |
| `ws_inode` | Per inode: kind, base content link or directory root, base length, symlink target |
| `ws_node` | Per inode and layer: parent, name, executable bit, size, and the *floor* below which a file reads the layer underneath |
| `ws_dirent` | Per directory, name and layer: the inode now bound there, or a removal |
| `ws_bind` | Inode numbers given to unchanged entries of base directories |
| `ws_extent` | Per inode, layer and revision: one write's file offset, spool offset, length and hash |
| `ws_op` | The ordered operation log: revision, layer, operation, inode, offset, length, names |
| `ws_cut` | Per snapshot request: basis and durability, cut revision, frozen and successor layers, origin, previous tree and version, state, tree, overlays, receipt |
| `ws_fold` | The new base of each inode the unfinished cut's build changed, until its commit |
| `ws_request` | Per edit batch: request hash and result |
| `ws_pin` | Local pins retaining committed trees and overlays, keyed `local/<request ID>` |

Inode numbers are never reused. An inode keeps its number across rename,
and an unlinked inode stays readable while open; it has no path in a
snapshot.

An unlinked inode that is still held, by a lookup reference or an open
handle, keeps the *detached tree* it is in: the inodes under the same
unlinked ancestor, with their entries. A removed directory still held lists
what it listed when it was removed, across snapshots, and nothing can be
created in it. A snapshot drops a detached tree once none of it is held and
all of it changed since the previous snapshot. Opening the workspace drops
every inode no path reaches.

Reads look at the newest row at or below the active layer, then at the
base. A file's bytes are its base content, then each layer's writes in
revision order, with zeros past a layer's floor (where a truncate cut the
file) that no later write covers.

## Snapshots

A snapshot request carries an ID, a basis (`Origin`, `Previous` or `Both`)
and a durability class, which the caller chooses and the receipt states
exactly:

| Request durability | Receipt class | What the receipt claims (`Receipt::closure`) |
| --- | --- | --- |
| `Local` | `LocalJournal` | `Closure::Local`: the whole closure of the tree, the overlays and their bases is in this node's `blocks.sqlite`, checked block by block and structurally, and retained there. Restorable from this node alone. |
| `LocalDeltaOnRetainedBasis` | `LocalDeltaOnRetainedBasis` | `Closure::RetainedBasis { claim }`: what the workspace wrote and attached is local and checked; the unchanged rest of the origin may be only upstream, kept by the retention claim named at creation. Not restorable from this node alone. |
| `Hosted` | `Hosted` | `Closure::Hosted`: the hosted authority's seal covers it. |

- A `Local` request first makes the origin's closure local if it is not
  yet: it copies what `blocks.sqlite` lacks from the upstream store, then
  checks every block and the structure of every directory and file. This
  happens once per workspace, before the cut; if a block is missing
  everywhere or a file or directory is malformed, the request fails and no
  cut is taken. A `Local` request never returns the weaker class.
- `LocalDeltaOnRetainedBasis` copies nothing of the origin, and a workspace
  created without a claim ([`Store::create`] rather than
  [`Store::create_with`]) refuses it before the cut.
- [`Workspace::local_closure`] reports, without reading any block, whether
  the closure is verified, whether there is an upstream store, and the
  retention claim. [`Workspace::verify_closure`] checks or hydrates it
  explicitly, for example when binding a mount.

A request moves through three persistent states:

| State | Durable transition | A restart |
| --- | --- | --- |
| Captured | The active layer's spool is synced; one transaction records the cut (request, basis, durability, cut revision, frozen layer, successor layer, origin, previous tree and version) and makes the successor active. | Resumes the same cut. Later edits stay in the successor. |
| Built | The tree and overlays are written to the block store, which is synced; the cut row records their CIDs. | Rebuilds from the frozen layer if needed, getting the same CIDs. |
| Committed | One transaction stores the receipt, its pin and the new previous cursor, and folds the frozen layer into the base. The frozen layer's spool is then deleted, unless an unlinked file that is still open holds writes in it. | Replays the receipt for the same request ID. |

Writers wait for the capture and for the commit transaction, not for the
build. Both take time in proportion to the edits in the frozen layer, not to
the size of the tree. The commit also reads, once each, the directories
between an edit in a removed tree and the top of that tree.

- The tree is computed bottom-up from the directories the frozen layer
  changed: each changed directory's map is edited from its base root, and
  unchanged subtrees and file chunks are reused without being read.
- `Both` compares the origin and the previous tree with the same result
  tree. The first previous basis is the origin.
- A snapshot with no edits repeats the tree CID and still advances the
  cursor version.
- At most one snapshot per workspace is unfinished. Another request fails
  with `Busy` until it finishes.
- A request ID replays its receipt, even after later edits. The same ID
  with other options fails with `RequestMismatch`.
- With `Durability::Hosted` the request stays `Pending` after the build.
  The hosted finalizer seals the closures, commits the receipt and cursor
  at its authority, then calls [`Workspace::commit`] with
  [`Commit::Hosted`], naming the cursor version it committed. A failed
  upload leaves the cut retryable and the cursor where it was.
  [`Workspace::capture`], [`Workspace::build`], [`Workspace::cut`],
  [`Workspace::pending`] and [`Workspace::committed_since`] expose each
  step and record to the finalizer.

## Edit batches and forks

- [`Workspace::apply`] applies an [`ApplyRequest`] as one revision, or
  nothing: attach a file or directory by its existing CID, make a
  directory or symlink, set the executable bit, rename or remove. The batch
  names the revision it expects, and its request ID replays its result.
- An attached object's whole closure is made local (copied from the
  upstream store where `blocks.sqlite` lacks it) and checked block by block
  and structurally before the batch is recorded. A missing block fails the
  batch with `Error::Incomplete`, a malformed file or directory with
  `Error::Fs`.
- [`Store::fork`] creates a workspace whose origin is a snapshot's tree,
  with its own previous cursor. The workspace ID is derived from the fork's
  request ID, so a retry finds the same workspace.
- [`Workspace::parent`] and [`Workspace::is_linked`] report where an inode
  is bound, for a mount's `..` and link counts.

## Durability

- Every edit is a journal transaction in write-ahead-log mode with
  `synchronous = NORMAL`. It survives a crash of the process, but not
  necessarily of the machine.
- `fsync` syncs the active spool and then commits a `FULL` journal
  transaction. That makes every earlier journal record durable, because the
  log is written in order.
- A cut syncs the frozen spool before recording the cut. A commit syncs the
  block store before recording the receipt.
- The build syncs the block store before the cut is recorded as built, so
  a receipt never names blocks that may be lost.
- After an unclean shutdown, writes newer than the last synced revision are
  checked against their hashes. A write whose spool bytes did not reach the
  disk is dropped. Only writes that no `fsync` covered can be lost.
- Opening a workspace also finishes an unfinished `Local` snapshot, so
  retrying it replays the receipt, then drops inodes no path reaches
  (nothing can hold them after a restart) and deletes spool files no write
  refers to. While a hosted snapshot is pending, opening keeps them.
- Before that, opening repairs what earlier versions left when they dropped
  a removed directory: entries recorded in it, its numbered base entries
  and rows naming it as a parent. No path from the root reaches them, so no tree changes; without
  the repair the next snapshot failed with `Corrupt`, and so did every open
  after it. [`Recovery`] counts the rows repaired. The check scans the
  journal, so it runs only if no open has checked it yet, or another writer,
  perhaps an earlier version, opened it since: every open advances the
  writer fence, and a check records the fence it ran at.
- A new spool file's directory entry is synced before the `fsync` or cut
  that acknowledges it, and the store, workspace and spool directories are
  created durably.
- When recovery drops a torn write, the file's length is recomputed from
  the writes and truncates that survive, so a lost write leaves no zeros
  past the old end.
- A full disk fails the edit, or the snapshot step, with `ENOSPC` and
  records nothing, whether the journal, the spool or `blocks.sqlite` is
  full. A snapshot that fails after its cut stays retryable.
- The writer fence is rechecked against the journal before every replay of
  a recorded snapshot, edit batch or commit, and inside the build and
  commit transactions; [`Workspace::check_fence`] does the same check on
  its own and changes nothing.
- Local pins are named `local/<request ID>` and hosted ones
  `hosted/<pin>`. A pin is never replaced: a commit naming a pin already
  in use fails.
- [`fault::Faults`] injects a failure, a full disk or a process abort at
  each durable transition, for crash tests.
