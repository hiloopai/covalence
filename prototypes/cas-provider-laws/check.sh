#!/usr/bin/env bash
# Check the Lean models and regenerate their test vectors for comparison.
# CI runs exactly this. It needs the pinned toolchain (see `lean-toolchain`)
# on PATH; it downloads nothing.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")"

echo "== toolchain"
lean --version
expected="$(sed 's/.*:nightly-/nightly-/' lean-toolchain)"
lean --version | grep --quiet --fixed-strings -- "$expected" || {
  echo "lean on PATH is not the pinned toolchain ($expected)" >&2
  exit 1
}

# The audit (Audit.lean) is part of the build: it fails on any theorem that
# depends on `sorry`, `native_decide` or a declared axiom.
echo "== build every model, the axiom audit and the vector generator; warnings fail"
lake build --wfail CasLaws cas-vectors

echo "== checked-in vectors are what the models generate"
for model in $(./.lake/build/bin/cas-vectors --list); do
  ./.lake/build/bin/cas-vectors "$model" | diff --unified "vectors/$model.json" - >/dev/null || {
    echo "vectors/$model.json is stale: run 'lake exe cas-vectors $model > vectors/$model.json'" >&2
    exit 1
  }
  echo "vectors/$model.json up to date"
done

drisl_vectors=../../crates/lib/dasl/tests/vectors/lean-profile-examples.jsonl
./.lake/build/bin/cas-vectors drisl-admission | diff --unified "$drisl_vectors" - || {
  echo "$drisl_vectors is stale: run 'lake exe cas-vectors drisl-admission > $drisl_vectors'" >&2
  exit 1
}
echo "$drisl_vectors up to date"

echo "ok"
