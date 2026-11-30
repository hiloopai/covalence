# CAS OverlayFS workspaces

Mount a read-only content-addressed storage (CAS) tree beneath a writable
Linux OverlayFS layer. A snapshot cut records changes as a canonical VFS
delta encoded in [DRISL](https://dasl.ing/drisl.html), the deterministic
binary encoding used by DASL (Data-Addressed Structures and Links).

The caller owns the mount namespace and keeps clients quiescent during a
cut. Keep the backing directories private. A cut preserves the attributes
represented by the tree's profile. The VFS format has no inode identity,
ownership, or extended attributes. Hardlinks share content in a cut and
restore as separate files. By default, a cut fails on special files.
When recording timestamps, mount scratch with `noatime` to keep symlink
reads during a cut from updating the upper directory's access times.
Composefs supports `CANDIDATE`. EROFS stores only modification time, so
timestamp profiles require checked FUSE. Checked FUSE supports `CANDIDATE`,
`TIMESTAMPS`, `TIMESTAMPS_32K` and `WORKER`. The timestamp profiles
store access, modification and change times. Only `WORKER` stores exact
permission bits.

Run a command in a private mount namespace and export the result:

```sh
sudo unshare -m --propagation private casfs-overlay \
  --source ./source --scratch /dev/shm --output ./result \
  -- sh -c 'printf "%s\n" hello > greeting.txt'
```

The command runs with the caller's privileges. It must exit and close all
workspace handles before the cut. The output contains the candidate-profile
tree under `tree/` and its DRISL delta in `delta.drisl`. The delta refers to
CAS blocks. Import the source and exported tree and diff them to reconstruct the blocks.
