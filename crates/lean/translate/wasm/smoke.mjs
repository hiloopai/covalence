#!/usr/bin/env node
// Differential smoke test: run every case of a case file on the Lean, Node and
// Wasmtime runners and check that the (normalized) outcomes agree.
//
// Usage: node tools/wasm-lean/smoke.mjs [tests/smoke.txt] [--jobs N] [--runners lean,node,wasmtime]
//          [--browsers]   (adds the opt-in engines jsc and spidermonkey; --engines is
//                          a synonym of --runners)
// Normalization (common.mjs): all NaNs of a type are equal; all non-null
// references are equal. An engine (not Lean) reporting `unsupported` (a type
// that cannot cross the JS boundary, a feature the engine lacks) is left out of
// that case's comparison. Exit status 1 if any case disagrees.
import { spawn } from "node:child_process";
import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { HERE, normalizeResult } from "./common.mjs";

const argv = process.argv.slice(2);
let caseFile = join(HERE, "tests", "smoke.txt");
let jobs = 4;
let runners = ["lean", "node", "wasmtime"];
for (let i = 0; i < argv.length; i++) {
  if (argv[i] === "--jobs") jobs = Number(argv[++i]);
  else if (argv[i] === "--runners" || argv[i] === "--engines") runners = argv[++i].split(",");
  else if (argv[i] === "--browsers") runners = [...new Set([...runners, "jsc", "spidermonkey"])];
  else caseFile = resolve(argv[i]);
}
const base = dirname(caseFile);
const cases = readFileSync(caseFile, "utf8").split("\n").map((l) => l.trim())
  .filter((l) => l && !l.startsWith("#")).map((l) => l.split(/\s+/))
  .map(([f, ...rest]) => [join(base, f), ...rest]);

function run(runner, args) {
  return new Promise((res) => {
    const p = spawn(process.execPath, [join(HERE, `run-${runner}.mjs`), ...args]);
    let out = "";
    p.stdout.on("data", (d) => (out += d));
    p.stderr.on("data", () => {});
    p.on("close", () => {
      try { res(JSON.parse(out.trim().split("\n").pop())); } catch { res({ outcome: "error", reason: out }); }
    });
  });
}

// Generate each module's Lean file once before running cases in parallel.
const results = new Array(cases.length);
let next = 0;
async function worker() {
  while (next < cases.length) {
    const i = next++;
    results[i] = await Promise.all(runners.map((r) => run(r, cases[i])));
  }
}
await Promise.all(Array.from({ length: jobs }, worker));

let bad = 0;
for (let i = 0; i < cases.length; i++) {
  const rs = results[i];
  const norm = rs.map(normalizeResult).filter((n, j) => runners[j] === "lean" || n !== "unsupported");
  const agree = norm.every((n) => n === norm[0]);
  if (!agree) bad++;
  const label = cases[i].map((x, j) => (j === 0 ? x.slice(base.length + 1) : x)).join(" ");
  console.log(`${agree ? "AGREE   " : "DISAGREE"} ${label}`);
  rs.forEach((r, j) => {
    if (!agree || j === 0 || (r.outcome === "unsupported" && runners[j] !== "lean")) {
      const detail = r.outcome === "values" ? JSON.stringify(r.values) : `${r.outcome}${r.reason ? ` (${r.reason})` : ""}`;
      console.log(`    ${runners[j].padEnd(8)} ${detail}`);
    }
  });
}
console.log(`\n${cases.length - bad}/${cases.length} cases agree across ${runners.join(", ")}`);
process.exit(bad ? 1 : 0);
