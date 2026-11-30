#!/usr/bin/env bash
# Build the CID-pinned core module from the locked dependencies and toolchain.
set -euo pipefail
cd "$(dirname "$0")/guest"
root=$(git rev-parse --show-toplevel)
registry=${CARGO_HOME:-$HOME/.cargo}/registry/src
export RUSTFLAGS="--cfg getrandom_backend=\"unsupported\" --remap-path-prefix=$root=/covalence --remap-path-prefix=$registry=/registry"
cargo build --locked --release -p covalence-experiments-structure-query-wasm --target wasm32-unknown-unknown --target-dir target \
  --config 'profile.release.panic="abort"' --config 'profile.release.strip=true' \
  --config 'profile.release.codegen-units=1' --config 'profile.release.lto=true'
