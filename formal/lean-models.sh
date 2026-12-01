#!/usr/bin/env bash
# Build every Lean model in the repository, with the pinned toolchain on PATH.
#
# - Each directory with a `lakefile.toml` is a Lake project. Every Lean file in
#   it must be one of the project's roots, so that no model sits there unbuilt.
#   The project's own `check.sh` runs if it has one, else `lake build --wfail`.
# - Every namespace with theorems in a project that has an `Audit.lean` must be
#   named there, so that no theorem escapes the axiom audit (which is what
#   rejects `sorry`, `native_decide` and declared axioms).
# - Each required OCI project supplies its own audit and compares the
#   checked-in vectors with its executable.
# - A Lean file outside any project is checked on its own with `lean`, unless
#   it is a byte-identical copy of a file a project builds or an experimental
#   Lean fixture or driver that imports the external Silmaril library.
#
# Downloads nothing. CI runs exactly this.
set -euo pipefail
cd -- "$(git -C "$(dirname -- "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)"

fail=0
complain() {
  echo "error: $*" >&2
  fail=1
}

mapfile -t projects < <(git ls-files -- '*lakefile.toml' | xargs -r -n1 dirname | sort -u)

for model in OciClosure RegistryOrigin RegistryServe RecipeConvergence; do
  for file in lakefile.toml Audit.lean check.sh; do
    git ls-files --error-unmatch "formal/models/$model/$file" >/dev/null 2>&1 ||
      complain "$model must track $file"
  done
  [[ -x "formal/models/$model/check.sh" ]] || complain "$model must have an executable check.sh"
done

for project in "${projects[@]}"; do
  echo "== Lake project $project"
  while IFS= read -r file; do
    name="$(basename -- "$file" .lean)"
    grep --quiet --fixed-strings -- "\"$name\"" "$project/lakefile.toml" ||
      complain "$file is not a root in $project/lakefile.toml, so nothing builds it"
  done < <(git ls-files -- "$project/*.lean")

  if [[ -f "$project/Audit.lean" ]]; then
    while IFS= read -r file; do
      [[ "$(basename -- "$file")" == Audit.lean ]] && continue
      grep --quiet --extended-regexp '^[[:space:]]*(private |protected )?theorem ' "$file" || continue
      audited=0
      while IFS= read -r namespace; do
        while IFS= read -r checked; do
          [[ "$namespace" == "$checked" || "$namespace" == "$checked".* ]] && audited=1
        done < <(sed -n 's/^#assert_standard_axioms[[:space:]]\+//p' "$project/Audit.lean")
      done < <(sed -n 's/^namespace[[:space:]]\+//p' "$file")
      [[ "$audited" == 1 ]] ||
        complain "$file has theorems, but $project/Audit.lean audits none of its namespaces"
    done < <(git ls-files -- "$project/*.lean")
  fi

  if [[ -x "$project/check.sh" ]]; then
    "$project/check.sh"
  else
    (cd -- "$project" && lake build --wfail)
  fi
done

while IFS= read -r file; do
  case "$file" in
    crates/lean/translate/assertion/fixtures/*.lean|crates/lean/translate/refinedc/fixtures/*.lean|tools/lean/*/*.lean)
      if grep --quiet --extended-regexp '^(public )?import Silmaril\.' "$file"; then
        echo "== external Silmaril input $file (see crates/lean/PORT.md)"
        continue
      fi
      ;;
  esac
  inside=0
  copy=""
  for project in "${projects[@]}"; do
    [[ "$file" == "$project"/* ]] && inside=1
    candidate="$project/$(basename -- "$file")"
    [[ -f "$candidate" ]] && cmp --silent -- "$file" "$candidate" && copy="$candidate"
  done
  [[ "$inside" == 1 ]] && continue
  if [[ -n "$copy" ]]; then
    echo "== $file is identical to $copy, which its project builds"
  else
    echo "== standalone model $file"
    lean -DwarningAsError=true -- "$file"
  fi
done < <(git ls-files -- '*.lean')

[[ "$fail" == 0 ]] || exit 1
echo "all Lean models ok"
