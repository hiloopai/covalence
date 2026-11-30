# Independent Linux mount client

This example uses only the public [`casfs.h`](../../include/casfs.h) and
[control ABI](../../docs/control-abi.md), including the
[Unix socket framing](../README.md#socket-packets). It links only libc. Run it
as the authorized mount UID and use socket and mount paths under trusted
ancestors. `map` opens an already provisioned root and reports its identity
and controls. It does **not** provision a mount, issue a grant, or take a
storage lease; the worker must do that before exposing the endpoint.

```sh
dir=crates/cas/mount/clients/independent
cc -std=c11 -O2 -Wall -Wextra -Werror -I "$dir/../../include" "$dir/casfs-client.c" -o casfs-client
./casfs-client socket "$SOCKET" map
./casfs-client ioctl "$MOUNT" "$SOCKET" info
```

Every online command accepts `socket SOCKET` or `ioctl MOUNT SOCKET`. Even
on the ioctl path, descriptor registration, ticket redemption and child
release use the socket. For a separate non-root daemon, set
`CASFS_DAEMON_UID` to the configured numeric service UID. `info` and `map`
fall back to v1 only on `ENOTTY`.
Results are `key=value` lines unless documented as binary. Remote failures
print `errno=N`, have empty stdout, and exit 1; usage and malformed replies
exit 2.

| Command | Behavior |
| --- | --- |
| `fork ID DEST tree CID_HEX` | Register the approved slot, issue `FORK_V2`, redeem its ticket, and print the 128-bit child ID. Use the binary CID (including codec and multihash) in lowercase hex, e.g. the `origin` value from `info`. |
| `fork ID DEST receipt RECEIPT_ID` / `fork ID DEST current` | Select a committed snapshot request or capture the live parent, subject to its controls. |
| `apply ID REV < batch` | Submit an existing v1 batch with the expected decimal revision. Only use this on a backend that advertises v1 `APPLY`; no v2 inline apply is defined. Do not automatically retry after a lost reply: a new upload changes the handle. |
| `snapshot ID local\|hosted > receipt` | Request a BOTH cut over v2. Stdout is the original 512-byte reply. Retry with the same ID and durability within the advertised horizon. Inspect the reply to distinguish a sealed receipt from a pending cut. |
| `casfs-client inspect < receipt` | Decode the request ID, profile, tree, labelled basis/delta pairs, cursor and retention. This is an offline wire inspection, not verification of stored objects or their current retention. |
| `unmount CHILD_ID` | Release a broker child from its parent's endpoint. Close child handles and release descendants before calling. The worker owns shutdown of top-level mounts. |

Use a new 16-byte ID for each mutation; pass 32 lowercase hex digits. For v2
persist the ID before the request. Its first eight bytes are little-endian
Unix seconds; its last eight bytes are randomly generated. Never change the
timestamp of an ambiguous retry. `raw COMMAND [ROOT_OVERRIDE]` sends stdin
as the body for a decimal native ioctl number; `register` submits exact batch
bytes. These probes exist to reproduce wire vectors, not as retry machinery.

## Portable checks

Run `bash "$dir/check.sh" --lean` from the checkout root with the pinned Rust
and Lean toolchains. The Rust fixture drives this client and `casctl` against
separate instances of the production socket handler. It compares both with
the published v1 control and batch vectors, normalizing only allocated
handles. The `wrong-uid` vector requires a distinct OS user and a mounted test;
`casctl` cannot supply a foreign root FD for `wrong-mount`. The independent
client exercises the latter via `SCM_RIGHTS`; the direct engine suite covers
both. Synthetic socket replay does not certify ioctl, mounts or durability.

The dependency-free pinned [Lean package](lean) builds a library and checks
its result via `lake env lean --run Check.lean`. On a mount, run both commands
in the writable fork, seal the cut, and compare the restored artifacts and
a clean rebuild on a second host. The supervisor, not the checker, supplies
the mounted directory and orchestrates the snapshot and restore.
