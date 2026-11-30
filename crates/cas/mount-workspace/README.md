# Local workspace mount driver

This Linux driver binds a writable Covalence workspace to the mount service.
The journal owns the edit order, fsync, cut, retention pin and replay result.
The mount adapter does not compute a replacement tree, delta, pin or receipt.
Content-addressed storage (CAS) names blocks using [content identifiers
(CIDs)](https://dasl.ing/cid.html).

`casfs-workspace` accepts the [fixture launcher's arguments](../mount/fixtures/block_store/README.md).
The launcher supplies one private state directory across restarts. Full-fixture
creation builds the acceptance scenario in a temporary in-memory CAS, copies
**only the origin's reachable blocks** into the local store and creates a new
workspace there. Recovery does not run the seeder.

## Run the fork broker as a dedicated user

The broker requires native Linux, read/write access to `/dev/fuse`, and
effective `CAP_SYS_ADMIN` in the user namespace that owns its mount namespace.
The daemon must retain that authority to unmount children. It uses direct
FUSE mounts with `allow_other`, `default_permissions`, `nodev` and `nosuid`.
When the mount syscall returns `EPERM`, broker startup returns
`EOPNOTSUPP`. The direct path bypasses both `fusermount3` and its
`user_allow_other` setting.

For a systemd service using a dedicated `casfs` account, set these directives
under `[Service]`. Set the same real and effective UID and GID, and let the
daemon's private mount namespace disappear on worker loss.

```ini
User=casfs
Group=casfs
AmbientCapabilities=CAP_SYS_ADMIN
CapabilityBoundingSet=CAP_SYS_ADMIN
NoNewPrivileges=yes
PrivateMounts=yes
PrivateUsers=no
PrivateDevices=no
UMask=0077
```

Any additional sandbox settings must allow opening `/dev/fuse`, reading
`/proc/self/fdinfo` and `/proc/self/mountinfo`, and calling `mount(2)` and
`umount2(2)`. If the unit restricts device access, allow `/dev/fuse rw`.

Provision the state and runtime directories before starting the service.

- Use a mode-0700 directory owned by `casfs` for `STATE`. Keep the block
  store, replay journal and any provider credentials there or under equally
  private directories. Run the local `policy STATE TENANT WORKSPACE_ID UID
  EPOCH` command as `casfs`. The client UID must differ from both `casfs`
  and root.
- Own the broker directory and any separate parent socket directory as
  `casfs`. For example, use mode 2750 and group `casfs-clients` on the
  broker directory, then grant the client membership in that group. The
  resulting sockets are mode 0660 and inherit the directory group. Use mode
  0750 and that group on `slots/` and its empty slot directories so the
  client can open a slot descriptor. If the daemon runs as root, sockets
  remain mode 0600 and are owned by the selected client UID.
- Use absolute paths without symlinks or `..`. Each directory in the mount,
  slot, socket and state paths must be owned by the daemon or root, with no
  group or other write bit. The client needs search access through the
  runtime directories. The client receives the mounted root via the socket
  and can use its descriptor across mount namespaces.

Start the local broker with `casfs-workspace create-empty STATE WORKSPACE_ID
BROKER/parent BROKER/parent.sock UID GID TENANT BROKER`. Pass the absolute
paths and the intended client's numeric UID and GID. Use `open-existing`
with the same state directory and workspace ID on restart.

Group membership grants socket connection access. The kernel supplies the
connecting UID and each packet's sender UID. Control ioctls carry the kernel's
request UID. Both transports admit only the configured UID and check live authority
before delivering a mounted root. Configure the clients to expect the numeric
`casfs` UID with `CASFS_DAEMON_UID` for the C tools or the `daemon_uid`
argument for the Python SDK. See the [fork and release
rules](../mount/docs/control-abi.md#version-2-durable-local-controls).

`create-empty-worker` selects `vc.cov.fs.x3.worker.c20.f10` (control code 4)
on native Linux. Supply a daemon-private state directory: the mount checks
do not protect direct access to the backing database. `open-existing` reads
the profile from the journal. Files and directories retain all nine `rwx`
bits across full and delta restore; create uses the caller's mode and umask.
Symlinks have mode 0777. All inodes belong to the UID/GID supplied at mount:
restoring as a different principal transfers the owner/group classes to that
principal without changing a bit. No numeric IDs are stored in the tree.

Linux `default_permissions` checks owner, supplementary group, and other
access and directory search. A foreign UID can read a public file but cannot
open a private 0600 file unless privileged under host policy. Only the mount
owner can mutate the workspace or invoke control operations, including in a
world-writable directory. Chown to another identity, special permission bits,
and device creation are refused. The mount uses `nosuid,nodev`, direct I/O and
zero kernel attribute TTL. This local profile is unavailable with kernel
caching or a broker domain. As on ext4, chmod does not revoke already open FDs.

The x2 timestamp and x3 worker profiles both support `utimensat` and
`futimens`. Linux handles POSIX and open-file-description advisory byte-range
locks locally within each mount.

Two optional flags after `GID` cache observations in the local daemon:

- `--cache-metadata` remembers attributes, link status and name lookups,
  including verified absence. Each table holds at most 131,072 entries.
- `--cache-basis-mib=N` holds up to N MiB of checked, unchanged basis ranges
  (0–4096, default 0). This is a payload budget; table overhead is additional.
  Reads with different offsets or requested lengths use different entries.

Both are off by default; broker domains refuse either cache when enabled. A committed edit (including `APPLY`), capture, or
snapshot fold clears them under the workspace lock. Reopening a workspace
starts with empty caches. A table clears when full; it never grants access.
The mount still checks the caller and persisted fence on each callback.
By themselves these flags leave direct I/O and zero kernel cache lifetimes in effect.

`--kernel-cache-ms=N` opts into a separate kernel cache for the local driver
(50–1000 milliseconds). Run as the mount principal's own UID and GID. The
kernel enforces owner-only access. With FUSE 7.44 epoch invalidation, the
workspace caches positive and negative names and attributes. Reply lifetimes
subtract observation age and 20 ms for tick rounding. Reply delivery and kernel
installation lag are additional; the knob cannot bound either. Ordinary file reads and
writes use direct I/O. Direct handles can still have clean file-backed private
pages, so every open file inode participates in page invalidation.

Both control transports notify before publishing. While the kernel processes
notifications, ordinary requests continue with zero metadata TTL. An open or
read that could refill pages requires another sweep. During the actual commit,
cache-filling callbacks wait. After four conflicting sweeps the **control**
returns `EBUSY`. Failed notification or repeated conflict disables metadata
caching for this mount and emits a diagnostic. The failed control does not
commit. A later control must still invalidate outstanding lines successfully.
If the kernel lacks epoch notification at startup, metadata TTL is zero from
the outset. Disabling cache fills does not evict existing mappings.

A separate connection probes the writer fence. Mismatch denies with `ESTALE`;
a transient probe error does not renew the lease. The deadline is half the
lease from the start of the last successful probe. A clean file-backed mapping
can fault with `SIGBUS` after invalidation. Its revocation budget includes
watchdog scheduling, the in-flight reply/control drain, and the kernel's last
invalidation acknowledgement. These terms are not bounded by the TTL knob.
Bytes already copied to private memory cannot be recalled.

`open-basis` with the kernel cache flag selects a local source-profile workspace's
**immutable origin**, under an explicit offline read grant for the lifetime of the mount. It
uses one-hour metadata lifetimes and retains verified file pages across
opens. An unmodified file *inside* a writable workspace remains subject to
the workspace lease. Remote providers and revocable per-block grants do not
use the immutable cache policy. Broker grants can be revoked independently of
the writer fence: the driver refuses `--kernel-cache-ms` and `open-basis` with
`TENANT BROKER_DIRECTORY`. Broker child mounts require kernel caching off.

Source-profile (x1) workspaces record automatic nanosecond modification and change times
in the local journal. Nonempty writes and truncates update both. Accepted mode
and ownership requests advance change time only, even when the requested values
already match. Renames update the moved inode's change time and both
times on its affected parent directories. By default the kernel gets fresh attributes
without a positive cache lifetime. Access time mirrors modification time: a
new inode reports its creation time for all three fields, but a read does not
advance access time. This profile stores no separate access time and does not
support explicit timestamp assignment or POSIX hard links. Untouched source
entries start at Unix epoch. Reopening the same journal preserves its times.
Restoring a snapshot into a fresh x1 workspace resets all three fields to
epoch, because x1 trees and deltas contain no timestamps.

This adapter accepts the candidate source profile and nonzero 16-byte workspace
IDs. `Adapter::bind` (used by
`casfs-workspace`) accepts only local snapshots, using the pin recorded by
the journal. A local receipt requires an offline-restorable closure including
the overlay bases. LOCAL verifies the origin and copies missing blocks from
upstream before capture, even when the workspace has a retention claim. If
hydration fails, no new cut is taken. The workspace API’s explicit
`LocalDeltaOnRetainedBasis` is never projected as wire LOCAL. This binding does
not implement v1 `FORK` or inline `Put` batches.

An embedding service can use `Adapter::bind_with_snapshot` to replace only
snapshot handling. A hosted-only handler must reject local and synthetic
requests before taking a cut. On commit it returns the hosted receipt with
the actual pin UUID bytes in `Retention::Pin`, not a pin derived from the
request ID. A pending result or error is forwarded without a local fallback.
Filesystem operations and `APPLY` still use the same bound journal.

Use a distinct request ID for each logical operation. A retry repeats the
same operation, including its edits or snapshot options. The wire cache
rejects reuse across operation types while a session is live. After a
restart the journal replays batches and snapshot cuts from separate
records; do not rely on it to reject an ID recycled across the two types.

## Local v2 worker

Provision one private `STATE` (0700), an empty mountpoint, and a broker
directory with up to 64 empty subdirectories under `slots/`. Use
[daemon-controlled directories](#run-the-fork-broker-as-a-dedicated-user).
Run the service in an exclusive, non-propagating mount namespace. Release worker
processes, descriptors and namespace references when fencing a dead worker.
The local broker and FUSE callbacks currently share a privileged process.

```sh
casfs-workspace policy STATE TENANT WORKSPACE_ID UID 1
unshare --mount --propagation private casfs-workspace map-empty STATE WORKSPACE_ID MOUNT SOCKET UID GID TENANT BROKER_DIRECTORY
```

Use `open-existing` for recovery. `TENANT` and `WORKSPACE_ID` are nonzero,
lowercase 32-digit hex IDs. The example starts at a local immutable origin;
it does not fetch a remote tree. `create-acceptance` provisions a writable
fixture. `policy` installs a single worker UID for this tenant and root and
all its child mounts; pass `deny` instead of UID to revoke. Epochs strictly
increase, including across regrant to a successor. A caller that still has
the old root or a ticket cannot redeem it under a revoked grant.

The [client](../mount/clients/workspace.py) takes an already-open directory
FD. Fork inputs select the parent's pinned origin, a committed v2 snapshot
request (within its lookup horizon), or the live revision. A live fork
captures a local BOTH cut before creating the child. Each child has a new
workspace journal, writer fence and previous cursor. The child's control
socket is `BROKER_DIRECTORY/control-<slot>`. When a workspace ends, close its
descriptors and call `release_child(parent, child_id)` on the parent capability.
Release descendants first (`EBUSY` otherwise). This unmounts the child and
frees its slot; it does not delete the journal. Replaying the original fork
in its window can remount the same child if its slot is free.
Receipts and child journals have separate retention from temporary tickets.

The request journal (`broker-v2.sqlite`) uses SQLite WAL with `synchronous=FULL`
on each connection. The intent and seed commit before the effect, and the
outcome commits before descriptor delivery. Idle collection skips a busy
writer; failures are logged and retried with a delay capped at 30 seconds.
Requests still enforce the retry deadline even when collection is delayed.
