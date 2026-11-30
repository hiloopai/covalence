# containerd layer reference

Compare the CAS root filesystem projection against a pinned Linux
`containerd/archive.Apply` replay of the same uncompressed layer archives.
The comparison is opt-in. The regular Rust test suite checks symlink ancestor
rejection without Go, containerd, a network connection, or Linux namespaces.

## Opt-in replay

Use Linux with user and mount namespaces enabled, Git, and Go 1.23.2 (the Go
version in the pinned containerd release workflow). No daemon, pulls, device
mounts, or `sudo` are needed. The build uses the pinned checkout's vendored Go
dependencies and does not fetch modules. Run from the repository root:

```sh
ref=crates/cas/oci/tests/reference
pin=207ad711eabd375a01713109a8a197d197ff6542
scratch=$(mktemp -d)
checkout="$scratch/containerd"
git init "$checkout"
git -C "$checkout" remote add origin https://github.com/containerd/containerd.git
git -C "$checkout" remote set-url --push origin disabled://push-disabled
git -C "$checkout" fetch --depth=1 origin "$pin"
git -C "$checkout" checkout --detach FETCH_HEAD
bash "$ref/run.sh" "$checkout" "$scratch/replay"
bash "$ref/run.sh" "$checkout" "$scratch/replay" check "$scratch/replay/fixtures"
COVALENCE_OCI_REFERENCE_FIXTURES="$scratch/replay/fixtures" \
    cargo test -p covalence-cas-oci --test reference projection_matches_containerd -- --ignored
```

With no extra arguments, `run.sh` writes the layers, snapshots, and an index
with provenance and layer order to `SCRATCH/fixtures`. Keep these outputs
outside the repository. Use `generate DIRECTORY` for a different destination,
`check DIRECTORY` to independently regenerate and compare its files byte for
byte, or `snapshot LAYER.tar...` to print JSON for an ordered stack of layers.

The worker opens no host paths after entering a private, size-limited tmpfs
chroot; the parent passes open read-only layer files. Each replay starts in a
new user, mount, PID, network, IPC and UTS namespace and has a two-minute
timeout. The mount disappears with the worker. Use this with trusted test
inputs only; it is not an extractor or a general-purpose sandbox for untrusted
images. Namespace root is mapped to the invoking user, so all fixture owner
IDs are `0:0` and arbitrary owners are not covered.

## Snapshot format

- `entries` lists each non-root entry once, sorted by its raw slash-separated
  relative path. The helper never follows symlinks when listing.
- `path` and `target` are literal UTF-8 strings where possible; otherwise
  `path_base64` or `target_base64` stores the raw bytes as padded base64.
- `kind` is `directory`, `file`, `symlink` or `fifo`. Files add `size` and
  lowercase hex `sha256`. TAR bytes, atime and ctime are not in the snapshot.
- `mode` is the numeric Linux permission and special bits without the type;
  `uid`, `gid`, `mtime_seconds` and `mtime_nanos` are numeric. `xattrs` maps
  UTF-8 names to base64 values; non-UTF-8 names go in `xattrs_base64` with both
  keys and values encoded as base64. Empty maps are omitted.
- Each member of a shared inode has `hardlink_group` (or
  `hardlink_group_base64`), the path of the first member in CAS path-key
  order. Keys join name components with NUL bytes, so this can differ from
  snapshot row order. Equal SHA-256 hashes do not imply a shared inode.
- The fixtures use fixed timestamps and explicit directory headers when a
  layer changes children. Custom TARs can leave directory mtimes dependent
  on the time of replay.

## Fixture provenance and limits

[`fixtures_linux.go`](fixtures_linux.go) adapts cases from containerd's pinned
[`pkg/archive/tar_test.go`][upstream-tests]. The ports encode the relevant
filesystem setups and expected diff entries as ordered TARs, with relative
entry names, explicit parents, fixed timestamps and `0:0` ownership. They do
not use containerd's diff writer to create the test inputs. The generated
manifest identifies the upstream cases: unpack, cross-directory hardlink
changes, whiteout deletion, a directory permission update, a directory
replacing a symlink, and a user xattr (with added fractional PAX mtime).

Local cases add a late opaque marker (upper files on both sides survive,
including one in a retained nested directory) and non-UTF-8 names, a symlink
target and a cross-layer hardlink. No parity case needs a write through a
symlink ancestor. The separate Rust test verifies that the projection rejects
such a write even when the symlink points inside the root, and that the failed
projection cannot be finalized.

Not ported: containerd-specific path normalization and traversal through
symlink ancestors, hardlinks to symlinks, implicit-directory wall-clock
metadata, device nodes, SELinux xattrs, overlay snapshotter mounts, tar
compression or the `Diff` writer itself. Byte-exact OCI import/export and
runtime restore are separate from this filesystem comparison.

The adapted fixtures are under Apache-2.0, copyright The containerd Authors.
This directory preserves upstream's [license](LICENSE.containerd) and
[NOTICE](NOTICE.containerd), including its Docker attribution. No containerd
implementation or Go dependencies are vendored into Covalence by this harness.

[upstream-tests]: https://github.com/containerd/containerd/blob/207ad711eabd375a01713109a8a197d197ff6542/pkg/archive/tar_test.go
