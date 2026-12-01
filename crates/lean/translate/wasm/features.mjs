#!/usr/bin/env node
// Wasm 3.0 feature probes (#634): one tiny module per feature, run through each
// engine's runner; a feature is supported when its probe's `run` export
// returns i32 42.
//
// Usage: node tools/wasm-lean/features.mjs [--engines lean,wasmtime,node,jsc,spidermonkey]
//          [--browsers] [--json] [--refresh]
//   prints the feature matrix (default engines: wasmtime, node, jsc, spidermonkey;
//   lean only when listed, since each Lean probe elaborates a module).
//
// As a library: `featureMatrix(engine)` (cached in .lake/wasm-lean-cache, keyed
// by the engine binary and flags) and `missingFeatures(engine, wasm)`: the
// features `wasm` needs (wasm-tools validation fails with the feature turned
// off) that the engine lacks. The shell runners call the latter when the
// engine rejects a module, and report `unsupported` instead of `invalid`.
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, readFileSync, renameSync, statSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { HERE, TOOLS_BIN, cacheDir } from "./common.mjs";
import { ENGINES } from "./shell-runner.mjs";

const WASM_TOOLS = process.env.WASM_TOOLS ?? join(TOOLS_BIN, "wasm-tools");

/** name -> [wasmparser feature (for module feature detection), probe WAT].
 * Every probe exports `run: [] -> [i32]` returning 42. */
export const PROBES = {
  "multi-value": ["multi-value", `(module (func $p (result i32 i32) (i32.const 40) (i32.const 2))
    (func (export "run") (result i32) (call $p) (i32.add)))`],
  "sign-extension": ["sign-extension", `(module (func (export "run") (result i32)
    (i32.add (i32.extend8_s (i32.const 0x1ff)) (i32.const 43))))`],
  "sat-float-to-int": ["saturating-float-to-int", `(module (func (export "run") (result i32)
    (i32.add (i32.trunc_sat_f32_s (f32.const 1e30)) (i32.const -2147483605))))`],
  "bulk-memory": ["bulk-memory", `(module (memory 1) (data (i32.const 0) "\\2a")
    (func (export "run") (result i32) (memory.copy (i32.const 8) (i32.const 0) (i32.const 1)) (i32.load8_u (i32.const 8))))`],
  "reference-types": ["reference-types", `(module (table $t 1 externref) (table $u 1 funcref)
    (func (export "run") (result i32) (i32.add (i32.const 41) (ref.is_null (table.get $t (i32.const 0))))))`],
  "extended-const": ["extended-const", `(module (global $g i32 (i32.add (i32.const 40) (i32.const 2)))
    (func (export "run") (result i32) (global.get $g)))`],
  "tail-call": ["tail-call", `(module (func $f (param i32) (result i32) (local.get 0))
    (func (export "run") (result i32) (return_call $f (i32.const 42))))`],
  "multi-memory": ["multi-memory", `(module (memory 1) (memory $b 1)
    (func (export "run") (result i32) (i32.store $b (i32.const 0) (i32.const 42)) (i32.load $b (i32.const 0))))`],
  "memory64": ["memory64", `(module (memory i64 1)
    (func (export "run") (result i32) (i32.store (i64.const 8) (i32.const 42)) (i32.load (i64.const 8))))`],
  "table64": ["memory64", `(module (table i64 2 funcref)
    (func (export "run") (result i32) (i32.add (i32.const 40) (i32.wrap_i64 (table.size)))))`],
  "simd": ["simd", `(module (func (export "run") (result i32)
    (i32x4.extract_lane 1 (i32x4.add (v128.const i32x4 0 40 0 0) (v128.const i32x4 0 2 0 0)))))`],
  "relaxed-simd": ["relaxed-simd", `(module (func (export "run") (result i32)
    (i32x4.extract_lane 0 (i32x4.relaxed_trunc_f32x4_s (v128.const f32x4 42.5 0 0 0)))))`],
  "function-references": ["function-references", `(module (type $t (func (result i32)))
    (func $f (type $t) (i32.const 42)) (elem declare func $f)
    (func (export "run") (result i32) (call_ref $t (ref.func $f))))`],
  "gc": ["gc", `(module (type $s (struct (field i32))) (type $a (array (mut i8)))
    (func (export "run") (result i32) (i32.add (struct.get $s 0 (struct.new $s (i32.const 40)))
      (i31.get_s (ref.cast (ref i31) (ref.i31 (i32.const 2)))))))`],
  "exceptions": ["exceptions", `(module (tag $e (param i32))
    (func (export "run") (result i32) (block $h (result i32) (try_table (catch $e $h) (throw $e (i32.const 42))) (i32.const 0))))`],
  "exnref": ["exceptions", `(module (tag $e (param i32))
    (func $inner (result i32) (block $h (result exnref) (try_table (catch_all_ref $h) (throw $e (i32.const 42))) (unreachable)) (throw_ref))
    (func (export "run") (result i32) (block $o (result i32) (try_table (catch $e $o) (drop (call $inner))) (i32.const 0))))`],
};

function probeBinary(name) {
  const wat = PROBES[name][1];
  const out = join(cacheDir(), `P${createHash("sha256").update(wat).digest("hex").slice(0, 16)}.wasm`);
  if (!existsSync(out)) {
    const tmp = `${out}.${process.pid}.tmp`;
    const r = spawnSync(WASM_TOOLS, ["parse", "-", "-o", tmp], { input: wat, encoding: "utf8" });
    if (r.status !== 0) throw new Error(`probe ${name}: ${r.stderr}`);
    renameSync(tmp, out);
  }
  return out;
}

function runnerOutcome(engine, wasm) {
  const extra = ENGINES[engine] ? ["--no-gate"] : [];
  const r = spawnSync(process.execPath, [join(HERE, `run-${engine}.mjs`), wasm, ...extra, "run"],
    { encoding: "utf8", timeout: 600_000 });
  const line = (r.stdout ?? "").trim().split("\n").filter((l) => l.startsWith("{")).pop();
  try { return JSON.parse(line); } catch { return { outcome: "error", reason: (r.stderr ?? "").slice(0, 300) }; }
}

/** Identity of an engine configuration, for the cache key. */
function engineKey(engine) {
  if (!ENGINES[engine]) return engine === "wasmtime" ? `wasmtime:${process.env.WASMTIME ?? TOOLS_BIN}` : `${engine}:${process.version}`;
  const bin = ENGINES[engine].bin();
  let st = "missing";
  try { const s = statSync(bin); st = `${s.size}:${s.mtimeMs}`; } catch {}
  return `${engine}:${bin}:${st}:${ENGINES[engine].flags.join(" ")}`;
}

/** {feature: {ok: bool, outcome, reason}} for one engine (cached). */
export function featureMatrix(engine, { refresh = false } = {}) {
  const key = createHash("sha256").update(engineKey(engine) + JSON.stringify(PROBES)).digest("hex").slice(0, 16);
  const file = join(cacheDir(), `features-${engine}-${key}.json`);
  if (!refresh && existsSync(file)) return JSON.parse(readFileSync(file, "utf8"));
  const m = {};
  for (const name of Object.keys(PROBES)) {
    const r = runnerOutcome(engine, probeBinary(name));
    const ok = r.outcome === "values" && r.values?.[0] === "i32:0x0000002a";
    m[name] = { ok, outcome: r.outcome, ...(ok ? {} : { reason: String(r.reason ?? JSON.stringify(r.values)).slice(0, 200) }) };
  }
  const tmp = `${file}.${process.pid}.tmp`;
  writeFileSync(tmp, JSON.stringify(m, null, 1));
  renameSync(tmp, file);
  return m;
}

/** wasmparser features that `wasm` needs, among `candidates` (none for a
 * module that is invalid with every 3.0 feature on). Over-approximates for
 * probes sharing a wasmparser feature (memory64 and table64 are both
 * `memory64`). */
export function moduleFeatures(wasm, candidates) {
  if (spawnSync(WASM_TOOLS, ["validate", "--features", "wasm3", wasm]).status !== 0) return [];
  return [...new Set(candidates)].filter((f) =>
    spawnSync(WASM_TOOLS, ["validate", "--features", `wasm3,-${f}`, wasm]).status !== 0);
}

/** Probe names that `engine` lacks and `wasm` needs. */
export function missingFeatures(engine, wasm) {
  const m = featureMatrix(engine);
  const lacking = Object.keys(PROBES).filter((p) => !m[p].ok);
  if (!lacking.length) return [];
  const needs = moduleFeatures(wasm, lacking.map((p) => PROBES[p][0]));
  return lacking.filter((p) => needs.includes(PROBES[p][0]));
}

// ---------------------------------------------------------------- CLI
if (import.meta.url === `file://${process.argv[1]}`) {
  const argv = process.argv.slice(2);
  let engines = ["wasmtime", "node", "jsc", "spidermonkey"], json = false, refresh = false;
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === "--engines") engines = argv[++i].split(",");
    else if (argv[i] === "--browsers") engines = ["lean", "wasmtime", "node", "jsc", "spidermonkey"];
    else if (argv[i] === "--json") json = true;
    else if (argv[i] === "--refresh") refresh = true;
    else { console.error(`unknown option ${argv[i]}`); process.exit(64); }
  }
  const ms = Object.fromEntries(engines.map((e) => [e, featureMatrix(e, { refresh })]));
  if (json) { console.log(JSON.stringify(ms, null, 1)); process.exit(0); }
  const w = Math.max(...Object.keys(PROBES).map((p) => p.length));
  console.log(`| ${"feature".padEnd(w)} | ${engines.join(" | ")} |`);
  console.log(`| ${"-".repeat(w)} | ${engines.map((e) => "-".repeat(e.length)).join(" | ")} |`);
  for (const p of Object.keys(PROBES)) {
    console.log(`| ${p.padEnd(w)} | ${engines.map((e) => (ms[e][p].ok ? "yes" : "no").padEnd(e.length)).join(" | ")} |`);
  }
  for (const e of engines) for (const p of Object.keys(PROBES)) {
    if (!ms[e][p].ok) console.log(`  ${e} ${p}: ${ms[e][p].outcome} ${ms[e][p].reason ?? ""}`);
  }
}
