#!/usr/bin/env bash
set -euo pipefail
case "${1:-}" in
  '') rust_only=false ;;
  --rust-only) rust_only=true ;;
  *) echo 'usage: check.sh [--rust-only]' >&2; exit 2 ;;
esac
if (( $# > 1 )); then echo 'usage: check.sh [--rust-only]' >&2; exit 2; fi
tool_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo_dir="$(cd -- "$tool_dir/../.." && pwd)"
cd "$repo_dir"
manifest="$tool_dir/Cargo.toml"
cargo fmt --manifest-path "$manifest" -- --check
cargo test --locked --manifest-path "$manifest"
cargo clippy --locked --manifest-path "$manifest" --all-targets -- -D warnings
check_tmp="$(mktemp -d "${TMPDIR:-/tmp}/refinedc-lean-check.XXXXXXXX")"
trap 'rm -rf -- "$check_tmp"' EXIT
for fixture in identity add1 constant max owned-byte owned-swap owned-u64-write owned-u64-void; do
  cargo run --locked --quiet --manifest-path "$manifest" -- \
    "$tool_dir/fixtures/$fixture.attributes" > "$check_tmp/$fixture.lean"
  diff -u "$tool_dir/fixtures/$fixture.lean" "$check_tmp/$fixture.lean"
  if [[ "$rust_only" == false ]]; then lake env lean -DwarningAsError=true "$check_tmp/$fixture.lean"; fi
done

if [[ "$rust_only" == false ]]; then
  {
    printf '%s\n' 'import Silmaril.Compile.C.Sem.RefinedCProgramsSignedLir'
    cat "$check_tmp/add1.lean"
    cat "$tool_dir/fixtures/add1-program.lean.inc"
    cat "$tool_dir/fixtures/add1-signed-lir.lean.inc"
  } > "$check_tmp/add1-program.lean"
  lake env lean "$check_tmp/add1-program.lean"
  {
    printf '%s\n' 'import Silmaril.Compile.C.Sem.RefinedCMax'
    cat "$check_tmp/max.lean"
    cat "$tool_dir/fixtures/max-program.lean.inc"
  } > "$check_tmp/max-program.lean"
  lake env lean "$check_tmp/max-program.lean"
  cat "$check_tmp/owned-byte.lean" "$tool_dir/fixtures/owned-byte-program.lean.inc" > "$check_tmp/owned-byte-program.lean"
  lake env lean "$check_tmp/owned-byte-program.lean"
  {
    printf '%s\n' 'import Silmaril.Compile.C.Sem.RefinedCOwnedLir' 'import Silmaril.Compile.C.Sem.RefinedCOwnedLirFrontend'
    cat "$check_tmp/owned-byte.lean"
    cat "$tool_dir/fixtures/owned-byte-program.lean.inc"
    cat "$tool_dir/fixtures/owned-byte-lir-program.lean.inc"
  } > "$check_tmp/owned-byte-lir-program.lean"
  lake env lean -DwarningAsError=true "$check_tmp/owned-byte-lir-program.lean"
  {
    printf '%s\n' 'import Silmaril.Compile.C.Sem.RefinedCOwnedRV64'
    cat "$check_tmp/owned-byte.lean"
    cat "$tool_dir/fixtures/owned-byte-program.lean.inc"
    cat "$tool_dir/fixtures/owned-byte-lir-program.lean.inc"
    cat "$tool_dir/fixtures/owned-byte-rv64-program.lean.inc"
  } > "$check_tmp/owned-byte-rv64-program.lean"
  lake env lean -DwarningAsError=true "$check_tmp/owned-byte-rv64-program.lean"
  {
    printf '%s\n' 'import Silmaril.Compile.C.Sem.RefinedCOwnedSwapFrontend' 'import Silmaril.Compile.C.Sem.RefinedCOwnedSwapLirFrontend'
    cat "$check_tmp/owned-swap.lean"
    cat "$tool_dir/fixtures/owned-swap-program.lean.inc"
  } > "$check_tmp/owned-swap-program.lean"
  lake env lean -DwarningAsError=true "$check_tmp/owned-swap-program.lean"

  {
    printf '%s\n' 'import Silmaril.Compile.C.Sem.RefinedCOwnedUint64WriterFrontend' 'import Silmaril.Compile.C.Sem.RefinedCOwnedUint64FrontendChecks'
    cat "$check_tmp/owned-u64-write.lean"
    cat "$tool_dir/fixtures/owned-u64-write-program.lean.inc"
  } > "$check_tmp/owned-u64-write-program.lean"
  lake env lean -DwarningAsError=true "$check_tmp/owned-u64-write-program.lean"

fi
