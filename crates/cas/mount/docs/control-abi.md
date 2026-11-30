# Linux control ABI v1

Use the same request bytes and Linux ioctl number on a mount's root directory
FD or its authenticated Unix socket. Only the transport envelope changes.
The mount service binds each endpoint to a principal, workspace and writer
fence. Neither a path nor a CID grants authority. No command publishes refs.

[`casfs.h`](../include/casfs.h) defines every offset. Start with 512 zero
bytes; set version `1`, size `512`, and the operation's fields. Integers are
little-endian, even on big-endian hosts. The request ID is opaque bytes, not
a host-endian integer. All unused bytes (including unused command payload and
CID-slot padding) and flags must be zero. Responses echo the 32-byte header,
not the request payload. No pointers, `long`, bitfields or embedded descriptor
numbers occur, so the argument layout is identical for 32- and 64-bit processes.
Use the header's `_IOWR` macros rather than hardcoding an architecture's ioctl
numbers. A socket error is a positive Linux errno; an ioctl fails with the
same errno. Errors have no response body.

- **GET_INFO:** returns the exact profile ID (1–63 visible ASCII bytes),
  workspace ID, immutable/private mode, origin, revision and permitted controls.
  Profile code `1` is `vc.cov.fs.x1.source.c20.f10`; `2` is `mount.memory.v1`,
  a volatile test profile; `3` is `vc.cov.fs.x2.times.c20.f10`;
  `4` is `vc.cov.fs.x3.worker.c20.f10`; `5` is `vc.cov.fs.x2.times.c15.f10`.
  Other profile IDs have code `0`. A zero workspace ID denotes an immutable
  origin without a workspace. GET_INFO accepts a zero request ID.
  A capability bit means this backend permits the control, not that all
  inputs, roots, durability classes or future fences will be accepted.
- **FORK:** register a directory with `SCM_RIGHTS`, then submit its handle
  and an authorized pinned tree. The service never interprets a remote FD
  number as a local FD. A successful fork consumes the destination and
  returns a child workspace and a one-shot mount ticket. Redeeming it yields
  the backend-issued workspace ID and destination FD; fork success alone is not
  mount success. Select a tree CID with `AT=0` or a committed receipt in this
  workspace with `AT=1` and its original request ID. A pending cut cannot
  be forked. Each child gets its own previous-snapshot cursor from the backend.
- **APPLY:** register an immutable batch and submit its handle and expected
  revision. The backend validates the complete batch and linked objects in
  the workspace's view. On success the handle is consumed; the response is
  the committed revision. A failed batch must not change the workspace.
- **SNAPSHOT:** select ORIGIN, PREVIOUS or BOTH and a durability class. A sealed
  response names the complete tree and cut. Each requested label has two
  distinct fields: its **basis tree** and **overlay CID**. The first previous
  basis is the fork root, so both labels may name identical pairs. Unrequested
  pairs are zero. A receipt echoes the request ID, exact profile and achieved
  durability. It records the previous cursor version and committed successor
  version (strictly newer), including for an unchanged tree. Retention is either
  a 16-byte opaque pin name or a Unix-seconds lease expiry. Replaying a receipt
  does not renew its retention. The engine does not compute CIDs, promote a
  local receipt to HOSTED, or manufacture retention guarantees. SYNTHETIC is
  a separate test class, never sufficient for LOCAL or HOSTED. A pending result
  carries the frozen cut but no CIDs, cursor transition or retention: retry
  the identical request before its Unix-seconds deadline. Once the engine observes
  expiry, that request stays expired even if the wall clock moves backward. There is no separate
  result store or durable ticket service in this engine.

  Version 1 cannot represent a local delta on a separately retained basis.
  Only SYNTHETIC, LOCAL and HOSTED are recognized; other durability codes
  return `EOPNOTSUPP` before capture. A future frame for lazy workers must
  identify the retained-basis claim as well as the achieved durability.

## Handles and replay

The caller must supply a nonzero 16-byte ID for FORK, APPLY and SNAPSHOT. Use
fresh IDs for different operations, even across control types. A successful
repeat on the same live engine returns identical bytes, including after later
edits and after the original input handle is consumed. A repeat cannot extend
or resurrect a mount ticket. IDs bind the **entire** request including the
handle; uploading the same bytes again produces a different handle. Access,
the live backend fence and effective capability are checked before replay.

Registered batches, destination FDs and unredeemed mount tickets expire after
60 seconds on the service's monotonic clock. Handles are unique in the daemon,
valid only for their issuing capability. Expired entries are discarded at next
access. The live limit is 64 tickets per engine. Replay records have a separate
4096-ID budget per engine and are never silently recycled; a full table still
serves known IDs. In-memory handles/replay do not survive daemon loss. Durable
snapshot or edit replay belongs to a persistent backend, not this registry.

## Edit bytes

The experimental upload grammar is a journal batch, **not** a canonical
overlay, digest input or portable tree encoding. Changes are applied in order
and become ordinary path changes at the resulting cut. Version and count are
little-endian `u16`. Count must be 1–256. Each record starts with `u8 opcode`,
`u8 flags`, `u16 path length`, `u32 value length`, followed immediately by the
two byte strings. There is no padding. The entire batch is at most 65,536 bytes.
Relative paths are 1–4095 bytes; components are 1–255 bytes, not `.` or `..`,
and contain no NUL. Paths need not be UTF-8. Values by opcode are listed in
the header. A symlink target is 1–4095 non-NUL bytes and is not normalized;
ATTACH carries one complete canonical binary CID accepted by `Cid32`, with
flag bit 0 for an executable entry. All other edit flag bits must be zero.

## Errors

| Errno | Condition |
| --- | --- |
| `ENOTTY` | Unknown ioctl number, including wrong encoded direction or size |
| `EOPNOTSUPP` | Unsupported ABI or batch version, edit opcode, backend capability or durability |
| `EINVAL` | Bad frame length or size field, nonzero flags or padding, missing ID, malformed payload, wrong handle kind |
| `EACCES` | Principal, mount or backend grant denied |
| `EROFS` | APPLY or SNAPSHOT on an immutable mount |
| `EALREADY` | Previously bound ID supplied with different bytes or operation |
| `ETIMEDOUT` | Unknown, foreign, consumed or expired handle, or expired pending cut |
| `EMSGSIZE` | Socket body exceeds 65,536 bytes (excluding command) or ancillary data was truncated; the decoder is not called |
| `E2BIG` | A batch passed directly to the decoder or engine exceeds 65,536 bytes, including its headers |
| `EDQUOT` | Ticket or replay budget full |
| `ENOTDIR` | Registered descriptor is not a directory |
| `EAGAIN` / `EBUSY` | Revision conflict / different pending request owns the cut |
| `ESTALE` / `ENOLINK` | Stale writer fence / invalid linked object |
| `ENOSPC` | Journal or spool has no space |
| `EIO` | Invalid receipt labels, policy, cursor, profile or backend failure without a specific errno |

Typed backend errors retain their details for Rust callers. The v1 wire result
exposes the distinct errno, not a partial frame or the identity of a competing
request. See the [wire vectors](../fixtures/control)
for byte-for-byte cases. No fixture is evidence of a kernel mount or durable capture.

## Version 2: durable local controls

On Linux use the header's distinct `INFO_V2`, `FORK_V2`, and `SNAPSHOT_V2`
numbers (5–7), version **2**, size **512**, the same reserved-zero flags,
padding and CID bounds. Negotiate with INFO: `ENOTTY` from a v1 daemon
permits fallback to v1 **reads only**. Do not downgrade a mutation. A new
daemon keeps v1 INFO byte-for-byte for representable workspaces and returns
`EOVERFLOW` for a wider ID. V2 never puts a truncated ID in the v1 slot.

* INFO: bytes 192–207 are the 16 journal bytes in hex display order. Offset
  208 is a little-endian `u64` retry horizon (seconds); offset 48 is the
  v2 control mask. The local broker advertises FORK and, on writers, LOCAL
  SNAPSHOT. No v2 inline APPLY is advertised. Without a durable provider the
  mask and horizon are zero.
* FORK: request layout as in v1; AT=2 means capture current state and both
  CID and receipt slots must be zero. Success means the child mount and
  socket are serving. Bytes 32–47 identify the child, 48–55 are the one-shot
  ticket. Send socket verb 3 with the parent root FD and the 8 ticket bytes
  to receive the mounted root via `SCM_RIGHTS`. Never treat the caller's
  directory FD as a privileged path. A retry can register a new FD for the
  same approved slot and obtain a new ticket without creating a workspace.
  A changed slot on the same request ID returns `EALREADY`. An unapproved
  directory, wrong parent root, or unauthorized tree CID returns `EACCES`.
  Redemption requires the issuing endpoint, its parent root FD and the
  authorized sender UID. A consumed ticket returns `ETIMEDOUT` under a
  live grant. A revoked grant or different sender UID returns `EACCES`
  without delivering a descriptor.
* RELEASE_CHILD_V2 (number 8): send a v2 frame on the parent root ioctl or
  socket, with a zero request ID and the 16-byte child ID at offset 32.
  Success echoes the header with an empty payload. Legacy socket verb 4
  takes the same child ID and parent FD and returns an empty body.
  All three use the same graceful release. `EBUSY` leaves the mount serving,
  its registration and writer lease intact, and outstanding tickets redeemable
  until their original deadlines. Release descendants, redeem or let tickets
  expire, and close all child descriptors; retry the same child ID. Success
  means the child has stopped and its slot is free; a duplicate is `ENOENT`.
  Release neither deletes the child journal nor extends the fork retry window.
  Before attempting unmount, the broker commits a release acknowledgement for
  this child. Journal contention is `EAGAIN`, never `EBUSY`: if the record
  could not be written the mount is still live; if its final deletion failed,
  the mount has drained but the acknowledgement remains. Retry the same child
  ID after contention clears. Other journal failures keep their errno (for
  example `ENOSPC`); fix the cause before retry. A retry can finish the
  recorded release while the grant epoch and slot have not been replaced.
* Worker loss: the launcher must fence the dead worker's exclusive, private
  mount namespace. No descriptor or ticket is restored. After recording release, the
  broker remembers the parent, child, slot and grant epoch. On restart the
  same grant can acknowledge release once if the original slot is uncovered
  and has not been reused. This acknowledgement cannot detach another mount.
* SNAPSHOT: v1 receipt layout, including the actual pin and both labelled
  pairs. Retrying a committed request returns the original cut and does
  not advance the cursor. Only LOCAL is implemented by the local broker.
* Request IDs: little-endian 64-bit issue time in Unix seconds followed by
  8 random bytes. Persist the complete ID before submitting. The broker
  rejects future and expired IDs (`ETIMEDOUT`). The retry window is 600 s,
  measured from issue time. A persistent clock floor prevents a backwards
  clock from resurrecting collected requests. An ambiguous expiry is terminal
  for automatic retry. Resolve the workspace or receipt with the operator.
* A FULL SQLite transaction binds `(tenant, parent, operation, ID)` to a
  fingerprint of the basis and, for forks, the selected broker slot. The
  durable intent records the creating UID, policy epoch, parent fence and
  independent random effect token. A second FULL transaction rechecks the
  current grant and finishes or verifies the journal effect for that token
  before committing its outcome. A crash between these databases resumes the
  same child creation or cut. The parent workspace lock excludes concurrent
  fence acquisition. An administrator's grant change serializes with effect
  publication; a subsequent delivery or ticket redemption checks live policy.
  `EALREADY` rejects changed inputs. `EDQUOT` limits active intents/outcomes
  to 4096 per tenant; expired rows and 60 s FD tickets are collected on
  access and during idle service. Expiring a row does not delete a child or
  its retained snapshot. Lost tickets themselves never survive a restart.
