#!/usr/bin/env bash
# Run from any directory; --rust-only skips Lean and its Mathlib dependency.
set -euo pipefail
case "${1:-}" in
  '') rust_only=false ;;
  --rust-only) rust_only=true ;;
  *) echo 'usage: check.sh [--rust-only]' >&2; exit 2 ;;
esac
if (( $# > 1 )); then
  echo 'usage: check.sh [--rust-only]' >&2
  exit 2
fi

tool_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo_dir="$(cd -- "$tool_dir/../.." && pwd)"
cd "$repo_dir"
manifest="$tool_dir/Cargo.toml"
cargo fmt --manifest-path "$manifest" -- --check
cargo test --locked --manifest-path "$manifest"
cargo clippy --locked --manifest-path "$manifest" --all-targets -- -D warnings
check_tmp="$(mktemp -d "${TMPDIR:-/tmp}/assertion-lean-check.XXXXXXXX")"
trap 'rm -rf -- "$check_tmp"' EXIT
for dialect in acsl cn; do
  case "$dialect" in acsl) fixture=AcslGenerated ;; cn) fixture=CnGenerated ;; esac
  cargo run --locked --quiet --manifest-path "$manifest" -- \
    "$dialect" contract "$tool_dir/fixtures/$dialect.contract" > "$check_tmp/$fixture.lean"
  diff -u "$tool_dir/fixtures/$fixture.lean" "$check_tmp/$fixture.lean"
  if [[ "$rust_only" == false ]]; then
    lake env lean "$check_tmp/$fixture.lean"
  fi
done

cargo run --locked --quiet --manifest-path "$manifest" -- \
  acsl contract "$tool_dir/fixtures/acsl-add1.contract" > "$check_tmp/AcslAdd1Generated.lean"
diff -u "$tool_dir/fixtures/AcslAdd1Generated.lean" "$check_tmp/AcslAdd1Generated.lean"

if [[ "$rust_only" == false ]]; then
  {
    echo 'import Silmaril.Compile.C.Sem.AssertionExecutionChecks'
    cat "$check_tmp/CnGenerated.lean"
    cat "$tool_dir/fixtures/CnExecutionProof.lean.inc"
  } > "$check_tmp/CnExecutionCheck.lean"
  lake env lean "$check_tmp/CnExecutionCheck.lean"
fi

if [[ "$rust_only" == false ]]; then
  {
    printf '%s\n' 'import Silmaril.Compile.C.Sem.RefinedCPrograms'
    cat "$check_tmp/AcslAdd1Generated.lean"
    cat "$tool_dir/fixtures/AcslAdd1ExecutionProof.lean.inc"
  } > "$check_tmp/AcslAdd1ExecutionCheck.lean"
  lake env lean "$check_tmp/AcslAdd1ExecutionCheck.lean"
fi

cargo run --locked --quiet --manifest-path "$manifest" -- \
  acsl contract "$tool_dir/fixtures/acsl-triangular.contract" > "$check_tmp/AcslTriangularGenerated.lean"
diff -u "$tool_dir/fixtures/AcslTriangularGenerated.lean" "$check_tmp/AcslTriangularGenerated.lean"
if [[ "$rust_only" == false ]]; then
  {
    printf '%s\n' 'import Silmaril.Compile.C.Sem.HarborTriangular'
    cat "$check_tmp/AcslTriangularGenerated.lean"
    cat "$tool_dir/fixtures/AcslTriangularExecutionProof.lean.inc"
  } > "$check_tmp/AcslTriangularExecutionCheck.lean"
  lake env lean "$check_tmp/AcslTriangularExecutionCheck.lean"
fi

cargo run --locked --quiet --manifest-path "$manifest" -- \
  cn contract "$tool_dir/fixtures/cn-ir-branch.contract" > "$check_tmp/CnIrBranchGenerated.lean"
diff -u "$tool_dir/fixtures/CnIrBranchGenerated.lean" "$check_tmp/CnIrBranchGenerated.lean"
if [[ "$rust_only" == false ]]; then
  {
    printf '%s\n' 'import Silmaril.CompCert.VCChecks' 'import Silmaril.CompCert.ControlFlowToRTLChecks' 'import Silmaril.CompCert.ControlFlowToRV64Universal'
    cat "$check_tmp/CnIrBranchGenerated.lean"
    cat "$tool_dir/fixtures/CnIrBranchExecutionProof.lean.inc"
  } > "$check_tmp/CnIrBranchExecutionCheck.lean"
  lake env lean -DwarningAsError=true "$check_tmp/CnIrBranchExecutionCheck.lean"
fi

cargo run --locked --quiet --manifest-path "$manifest" -- \
  cn contract "$tool_dir/fixtures/cn-ir-mutable.contract" > "$check_tmp/CnIrMutableGenerated.lean"
diff -u "$tool_dir/fixtures/CnIrMutableGenerated.lean" "$check_tmp/CnIrMutableGenerated.lean"
if [[ "$rust_only" == false ]]; then
  {
    printf '%s\n' 'import Silmaril.CompCert.MutableAssertion'
    cat "$check_tmp/CnIrMutableGenerated.lean"
    cat "$tool_dir/fixtures/CnIrMutableExecutionProof.lean.inc"
  } > "$check_tmp/CnIrMutableExecutionCheck.lean"
  lake env lean -DwarningAsError=true "$check_tmp/CnIrMutableExecutionCheck.lean"
fi

# Fresh signed-add goals observe the retained ELF's actual signed low32 return.
for dialect in acsl cn; do
  case "$dialect" in acsl) fixture=AcslSignedX86Add ;; cn) fixture=CnSignedX86Add ;; esac
  cargo run --locked --quiet --manifest-path "$manifest" -- \
    "$dialect" contract "$tool_dir/fixtures/$dialect-signed-x86-add.contract" > "$check_tmp/${fixture}Generated.lean"
  diff -u "$tool_dir/fixtures/${fixture}Generated.lean" "$check_tmp/${fixture}Generated.lean"
  if [[ "$rust_only" == false ]]; then
    {
      echo 'import Silmaril.Compile.C.Sem.C0SignedX86Add'
      cat "$check_tmp/${fixture}Generated.lean"
      cat "$tool_dir/fixtures/${fixture}ExecutionProof.lean.inc"
    } > "$check_tmp/${fixture}ExecutionCheck.lean"
    lake env lean -DwarningAsError=true "$check_tmp/${fixture}ExecutionCheck.lean"
  fi
done
if [[ "$rust_only" == false ]]; then
  {
    echo 'import Silmaril.Cerberus.Assertion.Pure'
    echo 'namespace AcslSignedAdd'
    tail -n +2 "$check_tmp/AcslSignedX86AddGenerated.lean"
    echo 'end AcslSignedAdd'
    echo 'namespace CnSignedAdd'
    tail -n +2 "$check_tmp/CnSignedX86AddGenerated.lean"
    echo 'end CnSignedAdd'
    cat "$tool_dir/fixtures/SignedX86AddAgreement.lean.inc"
  } > "$check_tmp/SignedX86AddAgreement.lean"
  lake env lean -DwarningAsError=true "$check_tmp/SignedX86AddAgreement.lean"
fi

cargo run --locked --quiet --manifest-path "$manifest" -- \
  cn contract "$tool_dir/fixtures/cn-buddy-split-loop.contract" > "$check_tmp/CnBuddySplitLoopGenerated.lean"
diff -u "$tool_dir/fixtures/CnBuddySplitLoopGenerated.lean" "$check_tmp/CnBuddySplitLoopGenerated.lean"
if [[ "$rust_only" == false ]]; then
  {
    echo 'import Silmaril.CN.Buddy.SplitWhileReadback'
    cat "$check_tmp/CnBuddySplitLoopGenerated.lean"
    cat "$tool_dir/fixtures/CnBuddySplitLoopExecutionProof.lean.inc"
  } > "$check_tmp/CnBuddySplitLoopExecutionCheck.lean"
  lake env lean -DwarningAsError=true "$check_tmp/CnBuddySplitLoopExecutionCheck.lean"
fi

cargo run --locked --quiet --manifest-path "$manifest" -- \
  cn contract "$tool_dir/fixtures/cn-buddy-split-general-loop.contract" > "$check_tmp/CnBuddySplitGeneralLoopGenerated.lean"
diff -u "$tool_dir/fixtures/CnBuddySplitGeneralLoopGenerated.lean" "$check_tmp/CnBuddySplitGeneralLoopGenerated.lean"
if [[ "$rust_only" == false ]]; then
  {
    echo 'import Silmaril.CN.Buddy.SplitWhileGeneralLir'
    cat "$check_tmp/CnBuddySplitGeneralLoopGenerated.lean"
    cat "$tool_dir/fixtures/CnBuddySplitGeneralLoopExecutionProof.lean.inc"
  } > "$check_tmp/CnBuddySplitGeneralLoopExecutionCheck.lean"
  lake env lean -DwarningAsError=true "$check_tmp/CnBuddySplitGeneralLoopExecutionCheck.lean"
fi

# Fresh unsigned64 writer goals use actual scalar/frame loads after actual calls.
for dialect in acsl cn; do
  case "$dialect" in acsl) fixture=AcslOwnedUint64Write ;; cn) fixture=CnOwnedUint64Write ;; esac
  cargo run --locked --quiet --manifest-path "$manifest" -- \
    "$dialect" contract "$tool_dir/fixtures/$dialect-owned-uint64-write.contract" > "$check_tmp/${fixture}Generated.lean"
  diff -u "$tool_dir/fixtures/${fixture}Generated.lean" "$check_tmp/${fixture}Generated.lean"
  if [[ "$rust_only" == false ]]; then
    {
      echo 'import Silmaril.Compile.C.Sem.RefinedCOwnedScalarWritePhysicalReadback'
      cat "$check_tmp/${fixture}Generated.lean"
      cat "$tool_dir/fixtures/${fixture}ExecutionProof.lean.inc"
    } > "$check_tmp/${fixture}ExecutionCheck.lean"
    lake env lean -DwarningAsError=true "$check_tmp/${fixture}ExecutionCheck.lean"
  fi
done
if [[ "$rust_only" == false ]]; then
  {
    echo 'import Silmaril.Cerberus.Assertion.Pure'
    echo 'namespace AcslOwnedUint64Write'
    tail -n +2 "$check_tmp/AcslOwnedUint64WriteGenerated.lean"
    echo 'end AcslOwnedUint64Write'
    echo 'namespace CnOwnedUint64Write'
    tail -n +2 "$check_tmp/CnOwnedUint64WriteGenerated.lean"
    echo 'end CnOwnedUint64Write'
    cat "$tool_dir/fixtures/OwnedUint64WriteAgreement.lean.inc"
  } > "$check_tmp/OwnedUint64WriteAgreement.lean"
  lake env lean -DwarningAsError=true "$check_tmp/OwnedUint64WriteAgreement.lean"
fi
