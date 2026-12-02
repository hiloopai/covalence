# Covalence Linux mount

This experimental interface connects Linux filesystem requests to a checked
tree or a private journalled workspace. Content-addressed storage (CAS) names
immutable objects by their [content identifiers (CIDs)](https://dasl.ing/cid.html).
The backend owns byte verification, stable identities, writer fencing and
snapshot durability; a transport cannot promote a local acknowledgement into
a hosted receipt. The source-tree profile does not encode hardlink groups.

Timestamp workspaces use `vc.cov.fs.x2.times.c20.f10` (control profile code 3)
or the 32 KiB leaf profile `vc.cov.fs.x2.times.c15.f10` (code 5). On native
Linux, `utimensat` and `futimens` can set access and modification time
independently; change time uses the operation's wall clock, and reads do not
advance access time. Linux clears the fraction at exactly `i64::MIN` or
`i64::MAX` seconds before forwarding explicit times to FUSE. The timestamp
snapshot format preserves those fractions when present. gVisor is unsupported:
`utimensat(path, [UTIME_OMIT, UTIME_NOW])` can forward NOW as a literal fraction.
The kernel checks permissions
against the mount's projected modes, and the workspace only admits mutations
from its bound UID. This does not add shared ownership, arbitrary permission
bits, special nodes, hard links or `RENAME_EXCHANGE`. Source mounts still
refuse explicit timestamp changes.

The [local worker profile](../mount-workspace/README.md) adds live permissions
and kernel-checked reads for other UIDs. The original profiles remain private.

## Using the mount

Implement `backend::Backend` against a scoped tree or workspace. With default
features disabled, the crate exposes the contract without FUSE. On Linux,
`service::serve` runs a root-directory ioctl and a Unix-domain socket against
one backend. Both accept the same [versioned control frames](docs/control-abi.md).
Use the [C client](clients/README.md) to send them. No control consumes a
filename in the tree, and no operation writes a ref.

With `KernelCache::Off`, the service defaults to eight FUSE dispatcher
threads. Set `COVALENCE_CAS_MOUNT_THREADS` to a decimal integer from 1 through
64, or return `SessionConfig::default().with_n_threads(count)` from
`Backend::session_config`. An explicit count takes precedence over a valid
environment value. Owner-only cached mounts use four workers because their
control operations can wait on kernel invalidation. Each worker allocates its
own request buffer. Invalid values or unsupported counts return `InvalidInput`
before the service mounts or opens its control socket.

To support root descriptor acquisition or fork-ticket redemption, implement
`Backend::authorize_handoff` for the bound principal and mount. Check live
authority even if a read lease is still valid. A failed check returns no
descriptor; the default policy returns `EOPNOTSUPP`.

For a disposable mount, build `cargo build -p covalence-cas-mount --bin
casfs-volatile`. Start `casfs-volatile MOUNT SOCKET UID GID` with an empty
mountpoint and a daemon-owned socket parent traversable by that user. The
daemon needs permission to mount FUSE and use `allow_other`; only the selected
UID can use its control service. Stop with SIGTERM. This example is volatile:
it exercises ordinary file operations but **cannot issue a snapshot receipt**.

`readonly::ReadOnly` uses the source-tree codec and accepts only checked
block facts for the requested CID. Supply a scoped provider that bounds each
read and rechecks authorization. Lookup, stat, directory listings and even
reads at or beyond EOF check that the directory entry's size matches the
linked raw block or file index root. Checking an index root does not fetch
its chunks; a nonempty range read checks only the index paths and chunks it
touches. Missing or inconsistent evidence returns `EIO`. The mount checks the
live grant after preparing read bytes. A denied file-data reply returns
`EACCES`, like denied metadata access, including during `sendfile` and
`splice`. The kernel reports a failed page-cache fill itself: before Linux
7.3.6 and 7.4, `sendfile` and `splice` of a direct-I/O file fill the page cache
unless the descriptor has `O_DIRECT`, and Linux 6.19 through 7.3.5 return
`EIO` for any failed fill. A syscall can return a prefix from earlier replies
if a later reply fails. The local workspace driver reports `ESTALE` when its
persisted writer fence no longer matches.

On native Linux, a mount with a revocable read grant and kernel caching off
serves memory-mapped files and readahead through the page cache under the
same live grant check as direct reads. The mount records each page it fills
before replying. At most 100 ms later a page sweep asks the kernel to
invalidate the filled range. So a filled page stays readable without another
check for at most **S = 100 ms plus the kernel's time to apply the
invalidation**. After that, the next access asks the mount again. Once the
grant is revoked, `read` fails at once and mapped pages stop being readable
within S when the kernel applies the sweep on time; a page fault then raises
`SIGBUS`. Rules and limits:

- A slow backend never stops the mount. A fill takes a record slot before its
  backend read, and its pages are swept only once it has replied. Pages being
  refilled are left out of a sweep, since Linux reads only pages it does not
  cache.
- The kernel has 100 ms to apply a sweep. If it is late or reports an error,
  the sweep keeps waiting (and retries the whole inode) while no grant change
  has been seen. After a live check has seen one (`ESTALE` or `EACCES`), a
  late sweep fails the mount closed: it refuses every later fill, ends fills
  in flight with `EIO`, invalidates every recorded inode, waits up to 100 ms
  and then aborts its FUSE connection through `/sys/fs/fuse/connections`.
  Mapped access then raises `SIGBUS`.
- An abort is not an eviction. Linux 7.3 rejects notifications after the
  abort, so a page whose invalidation the kernel has not applied by then may
  stay readable through an existing mapping. Without the control filesystem
  the mount cannot abort and waits for the invalidations.
- At most 1,024 inodes are in flight or recorded between sweeps. Until the
  sweeper runs, or while all slots are taken, a fill waits; after 200 ms it
  fails with `EIO` (a fault raises `SIGBUS`).
- Stopping the service, or a lapsed fence, closes fills the same way, and
  aborts only if the final invalidations miss the deadline. On `Off` mounts
  the service runs no periodic fence observer (only `Workspace` caching has
  one), so grant changes are seen by live checks.
- Lookups, attributes and the admission of an ordinary read may use the
  backend's bounded admission cache (`Backend::read_info`; the hosted
  client's read lease lasts at most 1 s). Data replies and page fills always
  check the grant live.

A standalone `MountFs` session cannot invalidate kernel pages and refuses
these reads with `EIO`.

The immutable mount caches decoded directory nodes. Its 16 MiB byte limit
counts their **encoded** sizes. In a fill test, 309 distinct 1,023-entry
leaves occupied 16 MiB encoded and increased process RSS by 95.4 MiB
(about 6×). This was one mount with that leaf shape, not a limit on RSS.
The mounted lookup benchmark uses `Legacy::local` over `MemoryCas`. The
memory store can return the immutable fact it verified at insertion. The
provider checks the requested digest, codec and byte limit, and the view
checks the live grant on each read. Other stores can supply bounded bytes for
the view to verify.

Ordinary read admission checks the pinned root block. Each operation checks
the blocks on the path it uses. Startup and control operations also check the
root's first directory entry.

Live inodes can retain resolved attributes and up to eight backing CIDs.
The mount rechecks these facts in order before using those attributes or
searching a resolved directory. Records share a 12 MiB budget and are
released with their inode. Deeper paths and inodes without a record use the
normal tree traversal.

The private, scoped read-only source checks the request UID in the daemon
and answers `access(2)` with the projected permissions. A lookup from the
root checks the root's first directory entry before resolving the name.
The kernel checks the executable bit for `execve(2)`.

Set `CASFS_FORGET_STATS=1` on a source mount to log a summary to stderr at
shutdown. It counts single and batch messages from Linux, the references
carried and released, and identities removed by `FORGET` or by closing an
already forgotten handle. It also counts admitted LOOKUP and GETATTR requests.
Live and peak identity counts include the permanent
root. `highest_inode` records the highest assigned inode observed in a lookup
reply. The summary is taken before releasing the remaining references at unmount.

Linux builds use `fuser` from upstream revision
`893dfeb4854828ad7ea1d68c934fa6a6964061f7` with local support for timed
negative lookup replies, exposing batched forget records, and eager shutdown
of sessions mounted directly by the daemon. Direct mount and unmount require
`CAP_SYS_ADMIN` in the user namespace that owns the mount namespace. After a
successful eager unmount, shutdown wakes and joins the FUSE
readers rather than waiting for the device to signal disconnection. A busy
unmount is still an error. The fork broker requires direct mounts. For other
services, a helper mount retains upstream cleanup and its connection check.
See the [source pin](../../../vendor/fuser/SOURCE.toml).
Distribute its
[MIT notice](notices/fuser-MIT.txt) with binaries that include it.
