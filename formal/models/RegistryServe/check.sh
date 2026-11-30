#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")"

expected="$(sed 's/.*:nightly-/nightly-/' lean-toolchain)"
version="$(lean --version)"
[[ "$version" == *"$expected"* ]] || {
  echo "lean on PATH is not the pinned toolchain ($expected)" >&2
  exit 1
}
lake build --wfail RegistryServeLaws registry-serve-vectors
./.lake/build/bin/registry-serve-vectors | diff -u vectors/registry-serve.json -
echo "vectors/registry-serve.json up to date"
