#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")"

expected="$(sed 's/.*:nightly-/nightly-/' lean-toolchain)"
version="$(lean --version)"
[[ "$version" == *"$expected"* ]] || {
  echo "lean on PATH is not the pinned toolchain ($expected)" >&2
  exit 1
}
lake build --wfail RegistryOriginLaws registry-origin-vectors
./.lake/build/bin/registry-origin-vectors | diff -u vectors/registry-origin.json -
echo "vectors/registry-origin.json up to date"
