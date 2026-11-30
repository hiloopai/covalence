# Complete local pack import

The Linux workload imports the exact pack objects, including commits beyond the
tip when present. It checks each framed Git OID, writes the unframed bytes to
SQLite, builds a persistent index, and reads the expected HEAD tree through a
reopened index. This measures raw object import, **not** filesystem projection.
Use immutable inputs validated by stock Git. It is not a network pack receiver.

From the workspace root, on Linux with GNU `time`, Python 3 and stock Git:

```sh
set -eu
scratch=$(mktemp -d)
pin=ffc253263a1375a65fa6c9f62a893e9767fbebfa  # Linux v6.6
cargo build --locked --release -p covalence-git-import --example kernel_import
driver=${CARGO_TARGET_DIR:-target}/release/examples/kernel_import
for depth in 1 8; do
  repo=$scratch/linux-$depth.git
  git init -q --bare "$repo"
  git -C "$repo" remote add origin https://github.com/torvalds/linux.git
  git -C "$repo" remote set-url --push origin DISABLED
  git -C "$repo" fetch --no-tags --depth="$depth" origin "$pin:refs/heads/pinned"
  git -C "$repo" symbolic-ref HEAD refs/heads/pinned
  python3 crates/git/bench/kernel.py "$repo" "$scratch/check-$depth" >"$scratch/stock-$depth.json"
  for reader in gix readat; do
    python3 crates/git/bench/kernel.py "$repo" "$scratch/db-$reader-$depth" \
      --driver "$driver" --reader "$reader" >"$scratch/$reader-$depth.json"
  done
done
```

At each depth, both importers must print the same `root`, `objects`, `bytes`
and `head_tree`; the root covers all index rows. The stock sample is `git fsck
--full`, which checks connectivity too but does **not** write a database. Do
not interpret the ratio of its time to import time as a decoder speedup. The
two candidate runs do identical work and use fresh databases. Report cache
state, ambient load, pack/index bytes, SQLite size, process peak RSS and raw
wall times; the generated databases can be discarded after verification.
