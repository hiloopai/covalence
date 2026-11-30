# Linux control conformance client

See also the [standalone client and pinned Lean checker](independent/README.md).

Build the C caller from the checkout root:

```sh
cc -std=c11 -O2 -Wall -Wextra -Werror crates/cas/mount/clients/casctl.c -o /tmp/casctl
```

With a disposable mounted workspace and its control socket, run these as the
mount's authorized UID. Use absolute paths under trusted ancestors. The suite
requests a local snapshot; use a quiescent workspace for byte comparisons.

```sh
python3 crates/cas/mount/clients/conformance.py /tmp/casctl "$MOUNT" "$SOCKET"
python3 crates/cas/mount/clients/socket_checks.py "$SOCKET"
```

To exercise workspace isolation with two mounts for the same UID, pass
`--foreign-root "$OTHER_MOUNT"` to `socket_checks.py`.

`conformance.py` sends matching frames through `ioctl(2)` on the mounted
directory, the socket, and `ioctl(2)` on a root FD acquired from that socket.
It compares every reply byte and errno. Kernel directory-ioctl failures are
failures, not skips. `--socket-only` explicitly tests just the socket.
The volatile demonstrator does not advertise edit, fork or snapshot support;
its operation-specific failures are not evidence of a successful cut. On a
backend that supports these operations, add `--apply-mkdir` to test batch
registration and edit replay, or `--fork-destination DIR` to test fork replay.
Neither option proves durability or mounts the returned child workspace.

Run `socket_checks.py "$SOCKET" --denied` as a different UID. An ordinary
second UID may be denied by pathname permissions; on a root-run service for a
non-root UID, running the check as root also tests the server's UID check.

## Socket packets

Use one Linux `AF_UNIX/SOCK_SEQPACKET` connection per request. Integers in
the payload are little-endian; descriptor numbers are **never** payload data.
The server checks the connecting UID with `SO_PEERCRED` and the sender's UID
on every packet with `SO_PASSCRED`. `casctl` checks the listener and the reply's sender UID
against the trusted socket directory's owner. The C clients accept root or
the caller's UID by default. Set `CASFS_DAEMON_UID` to the configured
numeric service UID for a separate non-root daemon. In `workspace.py`, pass
the same UID as `Mount(..., daemon_uid=uid)`.

A root daemon's endpoint is mode 0600 and owned by the authorized UID.
A root-owned mode-0711 parent allows the client to traverse without changing
the directory. A non-root daemon serving a separate UID owns the mode-0660
endpoint, and the client needs access through its group. See the
[non-root broker setup](../../mount-workspace/README.md#run-the-fork-broker-as-a-dedicated-user).

| Command | Bytes after the four-byte command | `SCM_RIGHTS` in request | Success |
| --- | --- | --- | --- |
| `CASFS_ACQUIRE_ROOT` | Empty | None | Empty body, one root directory FD |
| `CASFS_REGISTER_BATCH` | Complete bounded batch | Root FD | Eight-byte handle |
| `CASFS_REGISTER_DIRECTORY` | Empty | Root FD, then destination directory FD | Eight-byte handle |
| Native ioctl number | Same frame as ioctl | Root FD | Same frame as ioctl |

The reply starts with a four-byte zero or positive Linux errno. Errors carry
no bytes or FDs after the errno. Request and response bodies are limited to
65,536 bytes. Truncated packets and ancillary messages return `EMSGSIZE`,
before batch decoding. A batch over the same byte limit passed directly to
the Rust decoder returns `E2BIG` instead.
The root must be the same live directory as the daemon's pinned FD (device and
inode); a bind alias of that same object is not a different workspace. The
shared engine checks the live grant and original writer fence even for root
acquisition, cached replies and ticket redemption. There
is no ref-publish operation on this transport.

To run a single call, feed raw request bytes on stdin. Successful reply bytes
go to stdout; a control failure writes `errno=N` to stderr and exits 1. Local
client/transport errors exit 2. For example:

```sh
awk -F '\t' '$1=="info" {print $3}' crates/cas/mount/fixtures/control/v1.tsv | xxd -r -p > /tmp/cas-info.req
/tmp/casctl ioctl "$MOUNT" GET_INFO < /tmp/cas-info.req > /tmp/cas-info.reply
/tmp/casctl socket "$SOCKET" GET_INFO < /tmp/cas-info.req | cmp - /tmp/cas-info.reply
```
