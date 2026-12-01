#!/usr/bin/env node
// Decode coverage over the spec testsuite: convert each `*.wast` with
// `wasm-tools json-from-wast`, run `wasm-lean` on every binary module that the
// script expects to decode (`module`, `assert_invalid`, `assert_unlinkable`,
// `assert_uninstantiable`, `assert_trap` module commands), and tally
// successes, UNSUPPORTED reasons and MALFORMED errors.
//
// Usage: node tools/wasm-lean/decode-coverage.mjs <testsuite/test/core> [--out DIR] [--elaborate N]
//   --elaborate N  additionally elaborates the first N generated Lean files with
//                  `lake env lean` (checks that the emitted syntax type-checks).
import { spawnSync } from "node:child_process";
import { mkdirSync, readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { ROOT, TOOLS_BIN, wasmLeanBin } from "./common.mjs";

const argv = process.argv.slice(2);
const dir = argv[0];
let out = join(ROOT, ".lake", "wasm-lean-coverage");
let elaborate = 0;
for (let i = 1; i < argv.length; i++) {
  if (argv[i] === "--out") out = argv[++i];
  else if (argv[i] === "--elaborate") elaborate = Number(argv[++i]);
}
if (!dir) {
  console.error("usage: decode-coverage.mjs <testsuite/test/core> [--out DIR] [--elaborate N]");
  process.exit(64);
}
mkdirSync(out, { recursive: true });
const bin = wasmLeanBin();
const tally = { ok: 0, unsupported: new Map(), malformed: new Map() };
const generated = [];
const wasts = readdirSync(dir, { recursive: true }).filter((f) => f.endsWith(".wast")).sort();
for (const f of wasts) {
  const stem = f.replace(/\.wast$/, "").replaceAll("/", "__");
  const wdir = join(out, stem);
  mkdirSync(wdir, { recursive: true });
  const j = spawnSync(join(TOOLS_BIN, "wasm-tools"),
    ["json-from-wast", join(dir, f), "--wasm-dir", wdir, "-o", join(wdir, "spec.json")], { encoding: "utf8" });
  if (j.status !== 0) { console.error(`skip ${f}: ${j.stderr.trim().split("\n")[0]}`); continue; }
  const spec = JSON.parse(readFileSync(join(wdir, "spec.json"), "utf8"));
  for (const c of spec.commands) {
    const wanted = ["module", "assert_invalid", "assert_unlinkable", "assert_uninstantiable", "assert_trap"];
    if (!wanted.includes(c.type) || !c.filename?.endsWith(".wasm")) continue;
    if (c.type === "assert_trap" && !c.filename) continue;
    const wasm = join(wdir, c.filename);
    const lean = wasm.replace(/\.wasm$/, ".lean");
    const r = spawnSync(bin, [wasm, "-o", lean], { encoding: "utf8" });
    const msg = r.stderr.trim();
    if (r.status === 0) { tally.ok++; generated.push(lean); }
    else {
      const key = msg.replace(/^(UNSUPPORTED|MALFORMED): /, "").replace(/ at offset 0x[0-9a-f]+/, "")
        .replace(/\(at offset 0x[0-9a-f]+\)/, "").slice(0, 120);
      const m = msg.startsWith("UNSUPPORTED") ? tally.unsupported : tally.malformed;
      m.set(key, (m.get(key) ?? 0) + 1);
    }
  }
}
const sum = (m) => [...m.values()].reduce((a, b) => a + b, 0);
console.log(`decoded: ${tally.ok}, unsupported: ${sum(tally.unsupported)}, malformed: ${sum(tally.malformed)}`);
for (const [k, n] of [...tally.unsupported].sort((a, b) => b[1] - a[1])) console.log(`  UNSUPPORTED x${n}: ${k}`);
for (const [k, n] of [...tally.malformed].sort((a, b) => b[1] - a[1])) console.log(`  MALFORMED   x${n}: ${k}`);
let elabFail = 0;
// Elaborate an evenly spread sample of the generated files.
const stride = elaborate ? Math.max(1, Math.floor(generated.length / elaborate)) : 1;
const sample = elaborate ? generated.filter((_, i) => i % stride === 0).slice(0, elaborate) : [];
for (const lean of sample) {
  const r = spawnSync("lake", ["env", "lean", lean], { cwd: ROOT, encoding: "utf8" });
  if (r.status !== 0) {
    elabFail++;
    console.log(`ELABORATION FAILED ${lean}\n${(r.stdout + r.stderr).trim().split("\n").slice(0, 6).join("\n")}`);
  }
}
if (elaborate) console.log(`elaborated ${sample.length} files, ${elabFail} failed`);
