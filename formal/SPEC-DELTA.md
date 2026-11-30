# Formal specification changes

This ledger records changes to the public models and the behavior they
describe. For later changes, add the public pull request link and name the
model and invariant. [Spec-drift rule](README.md)

| Area | Model and behavior |
| --- | --- |
| Filesystem deltas | Replay reconstructs the result. Recomputing writes between the original and final views removes changes undone by a later snapshot. The structured model relates nested changes and canonical change maps to the same path views. [Filesystem delta laws](../crates/cas/vfs/formal/README.md) |
| Checked providers | A mirrored read retries after a miss and a fresh authorization check. Hits and errors are terminal. Chaining is associative for a fixed query and stable authorization, and the checked view returns a block verified under the original scope. [Mirrored provider](../prototypes/cas-provider-laws/MirroredProvider.lean) |
| Workspace durability | A snapshot retry recovers the original receipt, and a lost acknowledgement can leave the local cursor behind the authority's cursor. Replaying a directory removal keeps a held child and its parent until reclamation is safe. [Snapshot model](../prototypes/cas-provider-laws/SnapshotLaws.lean), [dual cursor](../prototypes/cas-provider-laws/DualCursor.lean), [directory removal](../prototypes/cas-provider-laws/RemovedDirectories.lean) |
| Revocable mounts | A prepared data reply is released only after checking the live grant and pinned identity. Page-cache fills are recorded before delivery so the sweeper can invalidate them. [Revocation delivery](../prototypes/cas-provider-laws/RevocationDelivery.lean) |
| Object index | Reservation and publication reject a group that would rebind an existing arena number. Detached merges preserve the identity of bindings they adopt. [Group commit](../prototypes/cas-provider-laws/ArenaGroupCommit.lean), [arena merge](../prototypes/cas-provider-laws/ArenaMerge.lean) |
