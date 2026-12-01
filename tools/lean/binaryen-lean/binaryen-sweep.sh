#!/usr/bin/env bash
# Run binaryen-lean over Binaryen's own test suite (docs/BinaryenLeanExe.md, "Binaryen
# test-suite sweep").
#
#   tools/binaryen-lean/binaryen-sweep.sh [BINARYEN_SRC] [OUTDIR]
#
# BINARYEN_SRC is a checkout of github.com/WebAssembly/binaryen; by default the tag
# matching the local wasm-opt ($BINARYEN_TAG, default version_133) is shallow-cloned
# into ${XDG_CACHE_HOME:-~/.cache}/silmaril/binaryen-<tag>. Its files are only read
# as test data (parsed by wasm-opt); nothing in it is executed.
#
# Inputs: every test/**/*.wasm, and every test/**/*.wat|*.wast that `wasm-opt
# --all-features` parses as a single module (spec scripts and multi-module lit
# files are skipped and counted). For each input:
#   wasm-opt --all-features -O2 → opt.wasm (reference size)
#   binaryen-lean (all inputs in ONE batch: remote.sh --batch) → lean.wasm
#   lean.wasm validated by wasm-opt; when binaryen-lean changed the module, the
#   exports are run with generated arguments (exec.mjs --auto, node) on in.wasm and
#   lean.wasm and must agree.
# Writes OUTDIR/summary.md (status histogram, pass-through reasons, optimised
# modules) and exits 1 on an invalid output, a behavioural difference or a driver
# error. $BINARYEN_LEAN overrides the runner as in run-diff.sh; $JOBS (default 8)
# bounds the parallel validation/execution.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
wasm_opt="${WASM_OPT:-wasm-opt}"

# --- internal: check one optimised module (called through xargs) ---
if [[ "${1:-}" == "--check-one" ]]; then
  d="$2"
  if ! "$wasm_opt" --all-features "$d/lean.wasm" -o /dev/null 2> "$d/validate.err"; then
    echo invalid > "$d/check"; exit 0
  fi
  for v in in lean; do
    perl -e 'alarm shift; exec @ARGV' "${EXEC_TIMEOUT:-30}" \
      node "$here/exec.mjs" "$d/$v.wasm" --auto > "$d/$v.out" 2>&1 || echo "exit/timeout: $?" >> "$d/$v.out"
  done
  if cmp -s "$d/in.out" "$d/lean.out"; then
    echo "ok $(grep -c '' "$d/in.out" || true)" > "$d/check"
  else
    echo differs > "$d/check"
  fi
  exit 0
fi

if [[ "${1:-}" == "--summarize" ]]; then
  out="$(cd "$2" && pwd)"
else
tag="${BINARYEN_TAG:-version_133}"
src="${1:-}"
if [[ -z "$src" ]]; then
  src="${XDG_CACHE_HOME:-$HOME/.cache}/silmaril/binaryen-$tag"
  [[ -d "$src/test" ]] || git -c advice.detachedHead=false clone -q --depth 1 --branch "$tag" https://github.com/WebAssembly/binaryen "$src"
fi
src="$(cd "$src" && pwd)"
out="${2:-$(mktemp -d /tmp/binaryen-lean-sweep.XXXXXX)}"
mkdir -p "$out"; out="$(cd "$out" && pwd)"

# 1. collect and assemble
skipped=0; total=0
: > "$out/inputs.txt"
while IFS= read -r f; do
  rel="${f#"$src"/}"
  name="$(printf '%s' "$rel" | tr '/' '_')"
  d="$out/m/$name"; mkdir -p "$d"
  total=$((total + 1))
  case "$f" in
    # .wasm inputs keep their original bytes (real producers' output) once wasm-opt reads them
    *.wasm) ok=0; "$wasm_opt" --all-features "$f" -o /dev/null 2>/dev/null || ok=1
            if [[ $ok == 0 ]]; then cp "$f" "$d/in.wasm"; fi ;;
    *) ok=0; "$wasm_opt" --all-features "$f" -o "$d/in.wasm" 2>/dev/null || ok=1 ;;
  esac
  if [[ $ok != 0 ]]; then skipped=$((skipped + 1)); rm -rf "$d"; continue; fi
  "$wasm_opt" --all-features -O2 "$d/in.wasm" -o "$d/opt.wasm" 2>/dev/null || cp "$d/in.wasm" "$d/opt.wasm"
  # binaryen-lean drops custom sections; strip them from the reference too, so the
  # size columns compare code.
  wasm-strip "$d/opt.wasm" 2>/dev/null || true
  echo "$name" >> "$out/inputs.txt"
done < <(find "$src/test" \( -name '*.wasm' -o -name '*.wat' -o -name '*.wast' \) -type f | sort)
echo "sweep: $total files, $skipped not parsed as one module, $(grep -c '' "$out/inputs.txt") inputs" >&2

# 2. binaryen-lean, one batch
rm -f "$out/m/batch.jsonl"
if [[ -n "${BINARYEN_LEAN:-}" ]]; then
  while read -r n; do echo "$n/in.wasm $n/lean.wasm"; done < "$out/inputs.txt" > "$out/m/batch.list"
  (cd "$out/m" && $BINARYEN_LEAN --batch batch.list > batch.jsonl) || true
else
  "$here/remote.sh" --batch "$out/m" || true
fi
[[ -s "$out/m/batch.jsonl" ]] || { echo "sweep: binaryen-lean produced no report" >&2; exit 1; }

# 3. check the modules binaryen-lean changed
node -e '
  const fs = require("fs"); const dir = process.argv[1];
  for (const l of fs.readFileSync(dir + "/batch.jsonl", "utf8").split("\n")) {
    if (!l.trim()) continue;
    const j = JSON.parse(l); const n = j.input.split("/")[0];
    fs.writeFileSync(`${dir}/${n}/lean.json`, l + "\n");
    if (j.status === "optimized") console.log(`${dir}/${n}`);
  }' "$out/m" > "$out/optimized.txt"
xargs -P "${JOBS:-8}" -I{} "$here/binaryen-sweep.sh" --check-one {} < "$out/optimized.txt"

printf '%s\n' "$src" "$tag" "$total" "$skipped" > "$out/meta.txt"
exec "$here/binaryen-sweep.sh" --summarize "$out"
fi

# 4. summary (`--summarize OUTDIR` redoes only this step)
{ read -r src; read -r tag; read -r total; read -r skipped; } < "$out/meta.txt"
status=0
node - "$out" "$src" "$tag" "$total" "$skipped" > "$out/summary.md" <<'EOF' || status=$?
const fs = require("fs");
const [out, src, tag, total, skipped] = process.argv.slice(2);
const SECTIONS = { 0: "custom", 4: "table", 5: "memory", 9: "elem", 11: "data", 12: "datacount", 13: "tag", 14: "strings" };
const names = fs.readFileSync(`${out}/inputs.txt`, "utf8").split("\n").filter(Boolean);
const size = (p) => { try { return fs.statSync(p).size; } catch { return NaN; } };
const hist = {}, reasons = {}, rows = []; let bad = 0;
const agg = { in: 0, opt: 0, lean: 0, smaller: 0, equal: 0, larger: 0, exercised: 0 };
for (const n of names) {
  const d = `${out}/m/${n}`;
  let j; try { j = JSON.parse(fs.readFileSync(`${d}/lean.json`, "utf8")); } catch { j = { status: "missing" }; }
  const key = j.status + (j.stage ? `:${j.stage}` : "");
  hist[key] = (hist[key] ?? 0) + 1;
  if (j.status !== "optimized") {
    const reason = String(j.reason ?? "").replace(/byte \d+/g, "byte N").replace(/\d+ bytes/g, "N bytes")
      .replace(/section \d+/g, (s) => `${s} (${SECTIONS[s.split(" ")[1]] ?? "?"})`)
      .replace(/import \S* is/g, "import … is");
    const r = `${key}: ${reason.slice(0, 100)}`;
    reasons[r] = (reasons[r] ?? 0) + 1;
    if (j.status === "error" || j.status === "missing") bad++;
    continue;
  }
  let check = "unchecked"; try { check = fs.readFileSync(`${d}/check`, "utf8").trim(); } catch {}
  if (!check.startsWith("ok")) bad++;
  const [bi, bo, bl] = [size(`${d}/in.wasm`), size(`${d}/opt.wasm`), size(`${d}/lean.wasm`)];
  agg.in += bi; agg.opt += bo; agg.lean += bl;
  agg[bl < bo ? "smaller" : bl === bo ? "equal" : "larger"]++;
  if (/^ok [1-9]/.test(check)) agg.exercised++;
  rows.push(`| ${n} | ${size(`${d}/in.wasm`)} | ${size(`${d}/opt.wasm`)} | ${size(`${d}/lean.wasm`)} | ${j.instrsIn} → ${j.instrsOut} | ${j.roundTrip} | ${j.folded} | ${check} |`);
}
console.log(`Binaryen ${tag} test suite (${src}): ${total} files, ${skipped} not parsed as one module by wasm-opt --all-features, ${names.length} inputs.\n`);
console.log("| status | modules |\n|---|---:|");
for (const [k, v] of Object.entries(hist).sort((a, b) => b[1] - a[1])) console.log(`| ${k} | ${v} |`);
console.log("\n| pass-through reason (numbers elided) | modules |\n|---|---:|");
for (const [k, v] of Object.entries(reasons).sort((a, b) => b[1] - a[1]).slice(0, 25)) console.log(`| ${k.replace(/\|/g, "\\|")} | ${v} |`);
console.log(`\nOptimised modules: ${rows.length}; bytes in ${agg.in}, wasm-opt -O2 ${agg.opt}, binaryen-lean ${agg.lean}; ` +
  `binaryen-lean smaller than -O2 on ${agg.smaller}, equal on ${agg.equal}, larger on ${agg.larger} ` +
  `(custom sections stripped from both); ` +
  `${agg.exercised} had exports run with generated arguments, all checks: ${bad ? "FAILURES" : "agree"}.\n`);
if (rows.length) {
  console.log("| module | bytes in | wasm-opt -O2 | binaryen-lean | instrs | roundTrip | folded | check (auto calls) |\n|---|---:|---:|---:|---|---|---|---|");
  for (const r of rows) console.log(r);
}
process.exitCode = bad ? 1 : 0;
EOF
cat "$out/summary.md"
echo "artifacts: $out"
exit "$status"
