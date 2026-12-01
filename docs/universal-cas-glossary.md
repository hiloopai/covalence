# Universal CAS glossary and #790 rename guide

## Identity, names, and lifetimes

| Term | Meaning |
| --- | --- |
| CID | The `covalence-lib-cid` crate represents CIDv1, composed of a version, codec, and multihash. The codec indicates how to interpret bytes. The multihash records the hash algorithm and digest. `Cid<Bdasl>` accepts the DASL codecs and SHA-256 or BLAKE3. A DRISL link carries a CID. A hash-only lookup and a typed CID comparison answer different questions. |
| Ref | A named pointer in a protocol that defines its update rules. A Git ref points to an object ID or symbolically to another ref. A CAS block link embeds a CID in a value. A mutable head or published workspace root needs its own publication and update contract. The base `Cas` trait addresses blocks by CID. |
| Collection | Qualify the term by API. A Prolly map is an ordered key/value collection represented by a root CID and a layout. A workspace records filesystem state and snapshots. CAS garbage collection releases claims and reclaims eligible blocks. |
| Namespace | A naming boundary defined by a layer. A Lexicon identifier names a schema. A KV key or adapter prefix selects a key space. A service namespace can define tenant authorization and lookup boundaries. CID identity follows the CID codec and multihash across those boundaries. |
| Hosted scope | A server-issued lifetime for staged writes under a service's authorization and publication rules. Use the server's scope identifier at the protocol boundary. The collecting CAS contract below governs store-local retention. |
| `ScopeId` | The collecting store's nonnegative `i64` lifetime ID. Zero is the permanent root. A scoped CAS credits writes to a scope and can hold or pin checked closures. Reads delegate to the shared parent CAS. Close and sweep apply the retention policy. |
| `DomainId` | A persistent 256-bit identity for an object-index numbering domain. A local alias pairs the domain with a nonzero object number. Object IDs and current content CIDs have separate roles. |
| Arena | An in-memory handle owner. Prolly's `Arena<L>` issues `MapId(u32)` handles into the issuing arena. Milawa's syntax arena uses dense `u32` indices. |

`ScopeOptions` pairs a retention policy with a DASL metadata hint capped at 4 KiB encoded. The default retains ordinary claims until close and sweep. The other policies cover pin-only, TTL, byte quota, explicit sweep, and moving ordinary claims to the parent at close. `ScopeInfo` reports identity, parent, options, and closed state. `ScopedCas` wraps the shared CAS, `ScopeStorage` supplies collecting backend operations, and `ScopeReader` owns an independent reader claim. Check `Cas::collects_scopes` when selecting a backend. See [scope source](../crates/cas/trait/src/scope.rs) and [object-index source](../crates/cas/object-index/src/lib.rs).

`Authority::domain(meta)` in the prover opens a job domain and returns a local `u64` row ID. `hold` keeps the checked root closure live until `close`. Object-index numbering uses the separate 256-bit `DomainId`.

## Filesystem layers

- [`covalence-cas-fs`](../crates/cas/fs/README.md) builds a bottom-up immutable directory tree. Each directory is one DRISL block, `["covalence.fs.dir.v1", mode, children]`, with sorted byte names and typed child links. Directory CIDs use dag-cbor and BLAKE3. Leaves use raw or dag-cbor codecs per directory mode, with SHA-256 or BLAKE3. `Trees` stores and checks one directory at a time and offers process-local `TreeId` handles. A successful directory read does not traverse or validate descendants.
- [`covalence-cas-vfs`](../crates/cas/vfs/SPEC.md) provides immutable snapshots, Prolly-backed directory and change maps, chunked files, and basis/result deltas. Edits return new roots and share unchanged subtrees. The experimental formats carry an `x1` generation tag. Use VFS for tree edits, range reads, snapshot comparison, delta replay, and Unix host capture or restore.
- [`covalence-cas-workspace`](../crates/cas/workspace/README.md) supplies mutable workspace state. The [mount](../crates/cas/mount) and [mount-workspace](../crates/cas/mount-workspace) crates implement mount-facing integration. The Linux `covalence-cas-overlay` crate mounts a ComposeFS base with a writable upper layer and harvests VFS deltas.

## Rust migration at #790

| API or implementation | Before | After |
| --- | --- | --- |
| CAS trait, memory and SQLite lifetimes | `ArenaId`, `ArenaOptions`, `ArenaInfo`, `ArenaError` | `ScopeId`, `ScopeOptions`, `ScopeInfo`, `ScopeError` |
| CAS trait backend and view types | `ArenaStorage`, `ArenaReader`, `ArenaScope` | `ScopeStorage`, `ScopeReader`, `ScopedCas` |
| CAS trait backend helper and creation | `arena_storage` helper, `store.arena(options)`, `store.open_arena(id)` | `scope_storage` helper, `store.scope(options)`, `store.open_scope(id)` |
| CAS trait methods | `Cas::arena_id`, `Cas::arena_info`, `Cas::arena_storage`, `Cas::collects_arenas` | `Cas::scope_id`, `Cas::scope_info`, `Cas::scope_storage`, `Cas::collects_scopes` |
| CAS trait diagnostics | `Error::Arena { source }`, `Op::ArenaInfo` | `Error::Scope { source }`, `Op::ScopeInfo` |
| CAS trait, memory and SQLite implementation files | `arena.rs` | `scope.rs` |
| Object index | `ArenaId`, `ArenaServer`, `arena.rs` | `DomainId`, `DomainServer`, `domain.rs` |
| Object index fields | `AliasCitation::arena`, `AliasRemap::arena`, `Error::InconsistentCounter { arena, .. }` | `AliasCitation::domain`, `AliasRemap::domain`, `Error::InconsistentCounter { domain, .. }` |
| Object index arguments | `arena: ArenaId` on numbering operations including `identify`, `slot_for`, and `attach` | `domain: DomainId`, including plan, shared-index, and retention attachment |
| Prover authority | `Authority::arena`, `Error::Closed { arena }`, `arena` arguments to `hold` and `close` | `Authority::domain`, `Error::Closed { domain }`, `domain` arguments to `hold` and `close` |
| Wiki replay and prover example | Old object-index names, `examples/arena.rs` | Domain names, `examples/domain.rs` |
| JS binding internals | Rust `list_arenas`, `ArenaId` | Rust `list_domains`, `DomainId` |
| Prolly and Milawa | `Arena` | `Arena` |

### Persisted and language boundaries

- SQLite keeps `blobs.arena_root`, its `arena_*` tables and indexes, and the `arena` columns. Reopen existing stores with the new Rust names. [SQLite scope source](../crates/cas/sqlite/src/scope.rs)
- Object-index DRISL records keep their `$type` values (`vc.cov.object-index.v1`, `vc.cov.object-index.v2`, `vc.cov.object-merge.v1`, and `vc.cov.commit.v1`), the v1 merge remap key `arena`, and the existing encoded bytes and CIDs. [Merge encoding](../crates/cas/object-index/src/merge.rs) · [History encoding](../crates/cas/object-index/src/history.rs)
- Structure-query remaps the renamed memory scope source path back to `crates/cas/memory/src/arena.rs` in the embedded panic location to preserve the pinned Wasm CID. [Build script](../experiments/structure-query/build.sh)
- JavaScript keeps `listArenas`, `resolveLocal`, `IndexedArena`, and `ArenaListOptions`, along with the `arenaId`, `arenaCount`, and `arenas` fields. Validation messages can use domain terminology. [Object-index binding](../crates/js/src/object_index.rs)
