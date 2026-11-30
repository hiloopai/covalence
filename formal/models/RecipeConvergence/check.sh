#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")"

expected="$(sed 's/.*:nightly-/nightly-/' lean-toolchain)"
version="$(lean --version)"
[[ "$version" == *"$expected"* ]] || {
  echo "lean on PATH is not the pinned toolchain ($expected)" >&2
  exit 1
}
lake build --wfail RecipeLaws recipe-vectors
./.lake/build/bin/recipe-vectors | diff -u vectors/recipe-convergence.json -
echo "vectors/recipe-convergence.json up to date"
