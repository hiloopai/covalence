# fuser library source

The import copies the MIT library at the commit in `SOURCE.toml`, not a registry release. `src/`, `build.rs`, `README.md`, `rustfmt.toml` and the license text are unmodified upstream inputs at import. `LICENSE.md` is named `LICENSE` here. The manifest omits the sibling test workspace member and example targets; the patch below adds nix's `event` feature for the Linux reader wakeup. Upstream build logic is retained. The examples (including GPLv2 translations), integration harness, CI and release files are not inputs to the library build and are not vendored.

To reconstruct the baseline in an empty directory, use a Git checkout of the recorded repository. Run from the Covalence root:

```sh
pin=893dfeb4854828ad7ea1d68c934fa6a6964061f7
dest=$(mktemp -d)
git -C "$FUSER_CHECKOUT" archive "$pin" src build.rs README.md rustfmt.toml LICENSE.md | tar -x -C "$dest"
mv "$dest/LICENSE.md" "$dest/LICENSE"
git -C "$FUSER_CHECKOUT" show "$pin:Cargo.toml" |
    sed '/^\[\[example\]\]$/,$d;s/^members = \["\.", "fuser-tests"\]$/members = ["."]/' |
    sed '${/^$/d;}' > "$dest/Cargo.toml"
diff -ru --exclude=SOURCE.toml --exclude=VENDORED.md "$dest" vendor/fuser
```

Keep local source patches as separate commits after the import. Review the resulting diff against this baseline; remove the patch and local source when an upstream pin supplies the required behavior. Ship the MIT notice with binaries incorporating fuser.

The Linux pure-Rust mount has one opt-in addition: a root-owned, single-reader
session created by a successful direct mount syscall can unmount eagerly, wake
its reader and wait for destruction. A helper mount retains upstream cleanup,
even if the daemon runs as root and tried a direct mount first. The patch uses
the existing request dispatcher; it does not change the FUSE protocol or the
default background session. The direct dependency in the mount crate is
intentional: a workspace-root Cargo patch would be ignored by a downstream
application that depends on the mount crate.

`Filesystem::with_worker` scopes synchronous callback dispatch to a worker.
The default executes the loop directly. Covalence uses it to enter a trace
session once for the worker's lifetime on both ordinary and eager mounts.

`KernelConfig::negotiated_abi` exposes the lower of the two INIT versions to
filesystem startup callbacks. It does not change what INIT sends on the wire.

`ReplyEntry::negative` returns a successful lookup with node ID zero and the
requested negative entry lifetime. The ABI structs used to construct that
reply and to exercise the session dispatcher derive `Default`.

Run `cargo test --manifest-path vendor/fuser/Cargo.toml --test eager_shutdown`
as root in an isolated Linux mount namespace with `/dev/fuse` to exercise
eager shutdown, including a busy mount and a blocked destructor.
