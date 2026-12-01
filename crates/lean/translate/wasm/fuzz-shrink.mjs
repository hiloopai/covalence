#!/usr/bin/env node
// Minimize a differential discrepancy with `wasm-tools shrink`.
//
// Usage: node tools/wasm-lean/fuzz-shrink.mjs <m.wasm> --call "<export> [args...]"
//          [--pair lean,wasmtime] [--attempts N] [-o out.wasm]
// The module stays interesting while (a) wasm-tools validates it with the 3.0
// features, (b) the call's export still exists, and (c) the two runners of
// `--pair` both give a conclusive outcome (not exhausted/timeout/error/
// unsupported) and their normalized results differ. Lean runs are the slow
// part, so the predicate runs the cheaper engine first.
import { spawnSync } from "node:child_process";
import { chmodSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { HERE, ROOT, TOOLS_BIN, normalizeResult } from "./common.mjs";

const WASM_TOOLS = process.env.WASM_TOOLS ?? join(TOOLS_BIN, "wasm-tools");
const INCONCLUSIVE = ["exhausted", "timeout", "error", "unsupported", "invalid", "malformed"];

function runner(name, wasm, call) {
  const [exp, ...args] = call.split(/\s+/);
  const r = spawnSync(process.execPath, [join(HERE, `run-${name}.mjs`), wasm, exp, ...args],
    { cwd: ROOT, encoding: "utf8", timeout: Number(process.env.FUZZ_SHRINK_TIMEOUT ?? 300) * 1000 });
  if (r.error) return { outcome: "timeout" };
  const line = r.stdout.trim().split("\n").filter((l) => l.startsWith("{")).pop();
  try { return JSON.parse(line); } catch { return { outcome: "error" }; }
}

function interesting(wasm, call, pair) {
  if (spawnSync(WASM_TOOLS, ["validate", "--features", "wasm3", wasm]).status !== 0) return false;
  const order = pair.includes("lean") ? [...pair.filter((p) => p !== "lean"), "lean"] : pair;
  const res = {};
  for (const p of order) {
    res[p] = runner(p, wasm, call);
    if (INCONCLUSIVE.includes(res[p].outcome)) return false;
  }
  return normalizeResult(res[pair[0]]) !== normalizeResult(res[pair[1]]);
}

const argv = process.argv.slice(2);
if (argv[0] === "--predicate") {
  // Invoked by wasm-tools shrink (through the wrapper script) on a candidate.
  const ok = interesting(argv[1], process.env.FUZZ_SHRINK_CALL, process.env.FUZZ_SHRINK_PAIR.split(","));
  process.exit(ok ? 0 : 1);
}
let input, call, pair = "lean,wasmtime", attempts = "200", out = null;
for (let i = 0; i < argv.length; i++) {
  if (argv[i] === "--call") call = argv[++i];
  else if (argv[i] === "--pair") pair = argv[++i];
  else if (argv[i] === "--attempts") attempts = argv[++i];
  else if (argv[i] === "-o") out = resolve(argv[++i]);
  else input = resolve(argv[i]);
}
if (!input || !call) {
  console.error('usage: fuzz-shrink.mjs <m.wasm> --call "<export> [args...]" [--pair a,b] [--attempts N] [-o out.wasm]');
  process.exit(64);
}
out ??= input.replace(/\.wasm$/, "") + ".min.wasm";
if (!interesting(input, call, pair.split(","))) {
  console.error("the input is not interesting (no conclusive discrepancy for this call and pair)");
  process.exit(1);
}
const dir = mkdtempSync(join(tmpdir(), "fuzz-shrink-"));
const pred = join(dir, "pred.sh");
writeFileSync(pred, `#!/bin/sh\nexec "${process.execPath}" "${join(HERE, "fuzz-shrink.mjs")}" --predicate "$1"\n`);
chmodSync(pred, 0o755);
const r = spawnSync(WASM_TOOLS, ["shrink", "--attempts", attempts, pred, input, "-o", out], {
  stdio: "inherit", env: { ...process.env, FUZZ_SHRINK_CALL: call, FUZZ_SHRINK_PAIR: pair },
});
if (r.status === 0) console.log(`minimized: ${out}`);
process.exit(r.status ?? 1);
