# Local workspace fixture startup

`start` executes the same foreground workspace daemon for creation and recovery.
It does not seed a store, inspect a journal, generate a receipt or mount a
fallback filesystem. The supervisor must stage a compatible executable as
`daemon` alongside `start`; `casfs-volatile` is not compatible.

The supervisor supplies `MOUNT_DAEMON`, `MOUNT_STATE`, `MOUNT_POINT`, `MOUNT_SOCKET`
(absolute paths), `MOUNT_SCOPE`, `MOUNT_ROLE` and `MOUNT_ACTION`. The state and mount
directories already exist. Use a local private state directory owned by the
daemon, and a socket path in a trusted directory. The supervisor owns stale
mount/socket cleanup after a crash; neither startup mode may delete state.

## Product daemon interface

```text
daemon OPERATION STATE WORKSPACE_ID MOUNT SOCKET UID GID
```

`WORKSPACE_ID` is exactly 32 lowercase hex digits. The fixtures use 1 for
`primary` and 2 for `peer`, left-padded with zeroes. These are deliberately
chosen fixture identities, not a general encoding of 128-bit workspace IDs
in a 64-bit ABI. `UID` and `GID` are both 65534. The daemon runs in the
foreground; the supervisor signals the PID it started.

| Scope / role | `fresh` operation | `reopen` operation |
| --- | --- | --- |
| `receipt` / `primary` | `create-empty` | `open-existing` |
| `receipt-full` / `primary` or `peer` | `create-acceptance` | `open-existing` |

The daemon follows this startup contract:

- Use `Store::open(STATE, None)`; the origin closure and snapshot blocks live
  in `STATE/blocks.sqlite`, with no upstream fallback.
- `create-empty`: store `Tree::empty(store.cas().clone(), Profile::CANDIDATE)`
  in that store. Call `store.create(id, Profile::CANDIDATE, origin, true)`.
  An existing ID is an error; do not reopen it or reset it.
- `create-acceptance`: seed only the pinned acceptance origin closure into
  that same store, then create the requested workspace. Never import expected
  result trees or overlays. If full-fixture seeding is unavailable, fail.
- `open-existing`: use `store.open_workspace(id)` on the same directory and
  exact ID. Do not seed a new origin, create a missing workspace or reuse the
  prior process's writer fence.
- Serve the recovered workspace through `covalence_cas_mount::service::serve`
  with its actual writer fence and the supplied mountpoint, socket and owner.
  Propagate open, recovery and service errors; never substitute the memory
  backend. A local sealed receipt must come from the workspace commit itself.

## Integration status

The `casfs-workspace` binary in `covalence-cas-mount-workspace` uses the
workspace crate from the same checkout. Start each qualification run with a
fresh, empty state directory; reuse it only for recovery within that run. Build with
`cargo build --release --locked -p covalence-cas-mount-workspace`. Stage that
binary as `daemon` and this executable as `start`. Only journal-committed local
receipts with a fully local closure are supported here. The launcher does
not enable hosted, synthetic or retained-basis-only acknowledgements.

Run `python3 -I -B crates/cas/mount/fixtures/block_store/test_start.py` for the launcher
tests. They check the process boundary without opening any store and are not
journal, FUSE or recovery evidence.
