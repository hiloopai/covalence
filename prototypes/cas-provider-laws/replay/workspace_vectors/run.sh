#!/usr/bin/env bash
set -euo pipefail
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd -- "$here/../../../.." && pwd)
cd -- "$repo"
cargo build --locked -p covalence-cas-workspace --example workspace_vectors --target-dir "$repo/target"
python3 -I -B "$here/run_vectors.py" \
    "$repo/target/debug/examples/workspace_vectors" "$here/../../vectors/dual-cursor.json"
