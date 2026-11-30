#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")"

expected="$(sed 's/.*:nightly-/nightly-/' lean-toolchain)"
version="$(lean --version)"
[[ "$version" == *"$expected"* ]] || {
  echo "lean on PATH is not the pinned toolchain ($expected)" >&2
  exit 1
}
lake build --wfail OciClosureLaws oci-closure-vectors
./.lake/build/bin/oci-closure-vectors | diff -u vectors/oci-closure.json -
echo "vectors/oci-closure.json up to date"
