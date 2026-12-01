#!/usr/bin/env bash
# Differential harness for `lake exe binaryen-lean` (docs/BinaryenLeanExe.md).
#
#   tools/binaryen-lean/run-diff.sh [OUTDIR]
#
# For every tools/binaryen-lean/corpus/**/*.wat:
#   wat2wasm → in.wasm; wasm-opt -O2 → opt.wasm; binaryen-lean --stats → lean.wasm
#   (all modules in ONE driver process: remote.sh --batch, one ssh round trip);
#   compare sizes and instruction counts, and run the calls of corpus/calls.txt on
#   each output with two engines, node (V8) and wasmtime (exec.mjs --engine);
#   for each engine the outputs must agree with the original's.
# A corpus file whose first line is `;; features: all` is assembled and optimised
# with every feature enabled (exceptions, SIMD, tail calls, ...).
#
# Writes OUTDIR/results.md (size/behaviour table) and OUTDIR/passes.md (per-pass
# statistics), prints both, and exits 1 on any behavioural mismatch of the
# binaryen-lean output or a driver error.
#
# The Lean executable is built on prodigy, not locally. By default the batch runs
# there through tools/binaryen-lean/remote.sh ($BINARYEN_LEAN_BRANCH selects the
# build). $BINARYEN_LEAN overrides it with a local command, called as
# `$BINARYEN_LEAN --batch batch.list --stats` inside OUTDIR.
# $ENGINES (default "node wasmtime") selects the execution engines.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
corpus="$here/corpus"
out="${1:-$(mktemp -d /tmp/binaryen-lean-diff.XXXXXX)}"
mkdir -p "$out"
out="$(cd "$out" && pwd)"
wasm_opt="${WASM_OPT:-wasm-opt}"
engines="${ENGINES:-node wasmtime}"
# Real Binaryen restricted to the passes binaryen-lean formalizes, in the same order
# (inline, then the function passes of `functionStages` -- none on main --, RUME): separates
# "missing pass" gaps from "weaker formalized pass" gaps.
subset=(--inlining --remove-unused-module-elements)

# Instruction count: non-structural lines of the flat text form.
count_instrs() {
  wasm2wat --enable-all "$1" 2>/dev/null |
    grep -Ev '^\s*\((module|type|func|export|import|global|memory|table|elem|data|start|tag|rec)\b|^\s*\)+\s*$' |
    grep -Evc '^\s*\(local ' || true
}

# Compare two outputs: "same", "trap" (equal once trap messages are erased: the Core
# semantics has a single trap, so which trap a module raises is not observable) or
# "differs".
same_behaviour() {
  if cmp -s "$1" "$2"; then echo same; return; fi
  local norm='s/trap: [^;]*?(?=( ; | host=|$))/trap/g'
  if cmp -s <(perl -pe "$norm" "$1") <(perl -pe "$norm" "$2"); then echo trap; else echo differs; fi
}

# JSON field of a one-line JSON file ("" if absent).
jfield() {
  node -e 'const fs=require("fs");try{const j=JSON.parse(fs.readFileSync(process.argv[1],"utf8"));const v=j[process.argv[2]];console.log(v===undefined?"":String(v))}catch{console.log("")}' "$1" "$2"
}

# Split calls.txt into one file per module.
awk -v dir="$out" '/^== /{f=dir "/" $2 ".calls"; printf "" > f; next} /^#/||/^$/{next} {print > f}' \
  "$corpus/calls.txt"

# 1. assemble and run wasm-opt
names=()
while IFS= read -r wat; do
  name="$(basename "$wat" .wat)"
  names+=("$name")
  d="$out/$name"; mkdir -p "$d"
  if head -1 "$wat" | grep -q '^;; features: all'; then
    wat2wasm --enable-all "$wat" -o "$d/in.wasm"
    "$wasm_opt" --all-features -O2 "$d/in.wasm" -o "$d/opt.wasm"
    "$wasm_opt" --all-features "${subset[@]}" "$d/in.wasm" -o "$d/sub.wasm"
  else
    wat2wasm "$wat" -o "$d/in.wasm"
    "$wasm_opt" -O2 "$d/in.wasm" -o "$d/opt.wasm"
    "$wasm_opt" "${subset[@]}" "$d/in.wasm" -o "$d/sub.wasm"
  fi
  rm -f "$d/lean.wasm" "$d/lean.json"
done < <(find "$corpus" -name '*.wat' | sort)

# 2. binaryen-lean, one batch
rm -f "$out/batch.jsonl"
if [[ -n "${BINARYEN_LEAN:-}" ]]; then
  for n in "${names[@]}"; do echo "$n/in.wasm $n/lean.wasm"; done > "$out/batch.list"
  (cd "$out" && $BINARYEN_LEAN --batch batch.list --stats > batch.jsonl) || true
else
  "$here/remote.sh" --batch "$out" --stats || true
fi
[[ -s "$out/batch.jsonl" ]] || { echo "run-diff: binaryen-lean produced no report" >&2; exit 1; }
# One JSON line per module, keyed by its input path.
node -e '
  const fs = require("fs"); const dir = process.argv[1];
  for (const l of fs.readFileSync(dir + "/batch.jsonl", "utf8").split("\n")) {
    if (!l.trim()) continue;
    const j = JSON.parse(l); const n = j.input.split("/")[0];
    fs.writeFileSync(`${dir}/${n}/lean.json`, l + "\n");
  }' "$out"

# 3. compare
fail=0
res="$out/results.md"; passes="$out/passes.md"
{
  printf '| module | bytes in | wasm-opt -O2 | wasm-opt subset | binaryen-lean | instrs in | -O2 | subset | binaryen-lean | lean status | roundTrip | folded |'
  for e in $engines; do printf ' %s |' "$e"; done; printf '\n'
  printf '|---|---:|---:|---:|---:|---:|---:|---:|---:|---|---|---|'
  for e in $engines; do printf -- '---|'; done; printf '\n'
} > "$res"
{
  printf '| module | pass: bytes / instrs / µs, in order |\n|---|---|\n'
} > "$passes"
for name in "${names[@]}"; do
  d="$out/$name"
  if [[ -s "$d/lean.json" && -f "$d/lean.wasm" ]]; then
    status="$(jfield "$d/lean.json" status)"
    stage="$(jfield "$d/lean.json" stage)"
    [[ -n "$stage" ]] && status="$status:$stage"
    variant="$(jfield "$d/lean.json" variant)"
    [[ -n "$variant" ]] && status="$status ($variant)"
    [[ "$status" == error* ]] && fail=1
  else
    status="error"; cp "$d/in.wasm" "$d/lean.wasm"; fail=1
  fi
  rt="$(jfield "$d/lean.json" roundTrip)"; folded="$(jfield "$d/lean.json" folded)"
  beh=()
  calls="$out/$name.calls"
  for e in $engines; do
    if [[ -s "$calls" ]]; then
      for v in in opt lean; do
        # node runs every call in process: bound the whole run (wasmtime bounds each call).
        perl -e 'alarm shift; exec @ARGV' "${EXEC_TIMEOUT:-60}" \
          node "$here/exec.mjs" --engine "$e" "$d/$v.wasm" "$calls" > "$d/$v.$e.out" 2>&1 ||
          echo "exit/timeout: $?" >> "$d/$v.$e.out"
      done
      case "$(same_behaviour "$d/in.$e.out" "$d/lean.$e.out")" in
        same) b="ok" ;;
        trap) b="ok (trap kind)" ;;
        *) b="**LEAN DIFFERS**"; fail=1 ;;
      esac
      case "$(same_behaviour "$d/in.$e.out" "$d/opt.$e.out")" in
        same) ;;
        trap) b="$b; wasm-opt: trap kind" ;;
        *) b="$b; wasm-opt differs" ;;
      esac
    else
      b="no calls"
    fi
    beh+=("$b")
  done
  {
    printf '| %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s |' "$name" \
      "$(wc -c < "$d/in.wasm" | tr -d ' ')" "$(wc -c < "$d/opt.wasm" | tr -d ' ')" \
      "$(wc -c < "$d/sub.wasm" | tr -d ' ')" \
      "$(wc -c < "$d/lean.wasm" | tr -d ' ')" \
      "$(count_instrs "$d/in.wasm")" "$(count_instrs "$d/opt.wasm")" "$(count_instrs "$d/sub.wasm")" \
      "$(count_instrs "$d/lean.wasm")" \
      "$status" "${rt:--}" "${folded:--}"
    for b in "${beh[@]}"; do printf ' %s |' "$b"; done; printf '\n'
  } >> "$res"
  node -e '
    const fs = require("fs");
    try {
      const j = JSON.parse(fs.readFileSync(process.argv[1], "utf8"));
      if (!j.passes) process.exit(0);
      const s = j.passes.map((p) => `${p.pass} ${p.bytes}/${p.instrs}/${p.us}`).join(" → ");
      console.log(`| ${process.argv[2]} | ${s} |`);
    } catch {}' "$d/lean.json" "$name" >> "$passes"
done

cat "$res"; echo; cat "$passes"
echo
echo "artifacts: $out"
exit "$fail"
