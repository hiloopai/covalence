#!/usr/bin/env node
// Differential fuzzing (#633 / #634 quick start): generate modules with
// `wasm-tools smith`, run every function export on a few argument vectors on the
// Lean runner, Node (V8) and Wasmtime, and compare modulo the conformance envelope.
//
// Usage: node tools/wasm-lean/fuzz-diff.mjs [--count N] [--profile scalar|wide|full|mix]
//          [--jobs J] [--out DIR] [--seed-base S] [--smith-fuel F] [--max-exports K]
//          [--lean-timeout SECS] [--lean-max-rss MB] [--no-canon-nans] [--start K] [--cases i,j,...]
//          [--engines lean,wasmtime,node[,jsc,spidermonkey]] [--browsers]
//          (default engines: lean, wasmtime, node; --browsers adds the opt-in
//           JS shells jsc (Safari) and spidermonkey (Firefox), see README)
//        node tools/wasm-lean/fuzz-diff.mjs --replay file.wasm [--profile P]
//          (re-run one module: every export, the same argument vectors)
//
// Each case `i` takes its smith seed from a deterministic PRNG keyed by
// (seed-base, i), so a run is reproducible; the seed bytes and the module are
// kept under DIR/cases/<i>/ for every case that does not fully agree.
// Summary lines go to DIR/results.jsonl, one per case.
//
// Envelope (what counts as agreement):
//  * results equal after normalization (common.mjs): NaNs of a type are one
//    value (the generated modules canonicalize NaNs unless --no-canon-nans);
//    non-null references are one value;
//  * trap matches trap (messages are not compared), uncaught exception matches
//    uncaught exception;
//  * `exhausted` (Lean fuel / engine stack) or a runner timeout on any side
//    makes the call inconclusive (logged, not a discrepancy);
//  * an engine rejecting a module that wasm-tools and Lean accept is engine
//    envelope behaviour (logged);
//  * a runner that cannot express a type (Node: v128 across the JS boundary)
//    is left out of that comparison.
import { spawn, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { appendFileSync, copyFileSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { basename, join, resolve } from "node:path";
import { HERE, ROOT, TOOLS_BIN, normalizeResult, wasmLeanBin } from "./common.mjs";

const WASM_TOOLS = process.env.WASM_TOOLS ?? join(TOOLS_BIN, "wasm-tools");

// ---------------------------------------------------------------- options
const argv = process.argv.slice(2);
const opt = {
  count: 300, profile: "mix", jobs: 4, out: join(ROOT, ".lake", "fuzz-diff"), seedBase: "silmaril",
  smithFuel: 1000, maxExports: 5, leanTimeout: 900, leanMaxRss: 4096, canonNans: true, replay: null, start: 0,
  engines: ["lean", "wasmtime", "node"],
};
const ALL_ENGINES = ["lean", "wasmtime", "node", "jsc", "spidermonkey"];
for (let i = 0; i < argv.length; i++) {
  const a = argv[i];
  if (a === "--count") opt.count = Number(argv[++i]);
  else if (a === "--start") opt.start = Number(argv[++i]);
  else if (a === "--profile") opt.profile = argv[++i];
  else if (a === "--jobs") opt.jobs = Number(argv[++i]);
  else if (a === "--out") opt.out = resolve(argv[++i]);
  else if (a === "--seed-base") opt.seedBase = argv[++i];
  else if (a === "--smith-fuel") opt.smithFuel = Number(argv[++i]);
  else if (a === "--max-exports") opt.maxExports = Number(argv[++i]);
  else if (a === "--lean-timeout") opt.leanTimeout = Number(argv[++i]);
  else if (a === "--lean-max-rss") opt.leanMaxRss = Number(argv[++i]);
  else if (a === "--engines") opt.engines = argv[++i].split(",");
  else if (a === "--browsers") opt.engines = [...new Set([...opt.engines, "jsc", "spidermonkey"])];
  else if (a === "--no-canon-nans") opt.canonNans = false;
  else if (a === "--replay") opt.replay = resolve(argv[++i]);
  else if (a === "--cases") opt.cases = argv[++i].split(",").map(Number);
  else { console.error(`unknown option ${a}`); process.exit(64); }
}
for (const e of opt.engines) {
  if (!ALL_ENGINES.includes(e)) { console.error(`unknown engine ${e} (${ALL_ENGINES.join(", ")})`); process.exit(64); }
}
// Batch runners (one process per module): every engine but Wasmtime (one CLI run per call).
const BATCH = opt.engines.filter((e) => e !== "lean" && e !== "wasmtime");

// ---------------------------------------------------------------- PRNG
/** Deterministic byte stream: SHA-256 in counter mode over (key, counter). */
function prngBytes(key, n) {
  const out = Buffer.alloc(n);
  for (let off = 0, ctr = 0; off < n; ctr++) {
    const h = createHash("sha256").update(`${key}/${ctr}`).digest();
    off += h.copy(out, off);
  }
  return out;
}
function rng(key) {
  let buf = prngBytes(key, 4096), pos = 0;
  return {
    u32() { if (pos + 4 > buf.length) { buf = prngBytes(key + "+", 4096); pos = 0; } const v = buf.readUInt32LE(pos); pos += 4; return v; },
    below(n) { return this.u32() % n; },
    pick(xs) { return xs[this.below(xs.length)]; },
  };
}

// ---------------------------------------------------------------- smith profiles
const OFF = [
  "--threads-enabled", "false", "--shared-everything-threads-enabled", "false",
  "--wide-arithmetic-enabled", "false", "--custom-descriptors-enabled", "false",
  "--custom-page-sizes-enabled", "false", "--compact-imports-enabled", "false",
  "--relaxed-simd-enabled", "false",
];
const BASE = [
  "--max-imports", "0", "--min-funcs", "2", "--max-funcs", "8",
  "--max-instructions", "300", "--max-memory32-bytes", String(1 << 20),
  "--max-memory64-bytes", String(1 << 20), "--max-data-segments", "8", "--max-element-segments", "8",
  "--max-table-elements", "64", "--max-nesting-depth", "8",
  "--multi-value-enabled", "true", "--tail-call-enabled", "true", "--bulk-memory-enabled", "true",
  "--saturating-float-to-int-enabled", "true", "--sign-extension-ops-enabled", "true",
];
const PROFILES = {
  // MVP numerics, control, one memory/table, tail calls, bulk memory, multi-value.
  scalar: ["--reference-types-enabled", "false", "--memory64-enabled", "false",
    "--max-memories", "1", "--max-tables", "1", "--gc-enabled", "false",
    "--exceptions-enabled", "false", "--simd-enabled", "false", "--extended-const-enabled", "false"],
  // + reference types, multi-memory, memory64/table64, extended-const.
  wide: ["--reference-types-enabled", "true", "--memory64-enabled", "true",
    "--max-memories", "3", "--max-tables", "3", "--gc-enabled", "false",
    "--exceptions-enabled", "false", "--simd-enabled", "false", "--extended-const-enabled", "true"],
  // + GC, typed function references, exceptions (try_table), SIMD (not relaxed).
  full: ["--reference-types-enabled", "true", "--memory64-enabled", "true",
    "--max-memories", "2", "--max-tables", "2", "--gc-enabled", "true", "--max-types", "20",
    "--limit-arrays-in-const-exprs", "true",
    "--exceptions-enabled", "true", "--max-tags", "4", "--simd-enabled", "true",
    "--extended-const-enabled", "true"],
};
function profileFor(i) {
  if (opt.profile !== "mix") return opt.profile;
  return ["scalar", "scalar", "wide", "full"][i % 4];
}

// ---------------------------------------------------------------- binary rewriting
function readLeb(b, p) {
  let r = 0, s = 0, c;
  do { c = b[p++]; r |= (c & 0x7f) << s; s += 7; } while (c & 0x80);
  return [r >>> 0, p];
}
function leb(n) {
  const out = [];
  do { let c = n & 0x7f; n >>>= 7; if (n) c |= 0x80; out.push(c); } while (n);
  return Buffer.from(out);
}
/** Rename exports to `f<k>` (functions) / `x<k>` (others): smith names may be
 * empty or contain control characters, which cannot cross a command line. */
export function sanitizeExports(bytes) {
  const parts = [bytes.subarray(0, 8)];
  let p = 8;
  while (p < bytes.length) {
    const id = bytes[p];
    const [size, q] = readLeb(bytes, p + 1);
    const end = q + size;
    if (id !== 7) { parts.push(bytes.subarray(p, end)); p = end; continue; }
    let [n, r] = readLeb(bytes, q);
    const body = [leb(n)];
    let fk = 0, xk = 0;
    for (let k = 0; k < n; k++) {
      let len; [len, r] = readLeb(bytes, r); r += len;
      const kind = bytes[r++];
      let idx; [idx, r] = readLeb(bytes, r);
      const name = Buffer.from(kind === 0 ? `f${fk++}` : `x${xk++}`);
      body.push(leb(name.length), name, Buffer.from([kind]), leb(idx));
    }
    const sec = Buffer.concat(body);
    parts.push(Buffer.from([7]), leb(sec.length), sec);
    p = end;
  }
  return Buffer.concat(parts);
}

/** A module whose only content is `k` exported functions `f0..f<k-1>` with
 * random numeric signatures (bodies `unreachable`): passed to `smith --exports`
 * so that every generated module has callable exports. */
function exportShape(r, profile) {
  const T = [0x7f, 0x7e, 0x7d, 0x7c]; // i32 i64 f32 f64
  // Results may also be references (wide/full) or v128 (full); parameters stay numeric.
  const R = profile === "scalar" ? T : profile === "wide" ? [...T, ...T, 0x70, 0x6f]
    : [...T, ...T, 0x70, 0x6f, 0x7b, 0x7b];
  const k = 1 + r.below(4);
  const types = [], funcs = [], exps = [], codes = [];
  for (let j = 0; j < k; j++) {
    const ps = Array.from({ length: r.below(4) }, () => r.pick(T));
    const rs = Array.from({ length: r.pick([0, 1, 1, 2]) }, () => r.pick(R));
    types.push(Buffer.from([0x60, ps.length, ...ps, rs.length, ...rs]));
    funcs.push(leb(j));
    const name = Buffer.from(`f${j}`);
    exps.push(leb(name.length), name, Buffer.from([0]), leb(j));
    codes.push(Buffer.from([3, 0, 0x00, 0x0b]));
  }
  const sec = (id, n, items) => { const b = Buffer.concat([leb(n), ...items]); return Buffer.concat([Buffer.from([id]), leb(b.length), b]); };
  return Buffer.concat([Buffer.from([0, 0x61, 0x73, 0x6d, 1, 0, 0, 0]),
    sec(1, k, types), sec(3, k, funcs), sec(7, k, exps), sec(10, k, codes)]);
}

// ---------------------------------------------------------------- argument vectors
const INTS32 = ["0", "1", "-1", "-2147483648", "2147483647", "2", "128", "255", "65535", "-65536", "31", "32"];
const INTS64 = ["0", "1", "-1", "-9223372036854775808", "9223372036854775807", "2", "4294967295",
  "4294967296", "-4294967296", "63", "64", "128"];
// Canonical NaNs only: the Wasmtime CLI passes floats as decimal text.
const F32 = ["0x00000000", "0x80000000", "0x3f800000", "0xbf800000", "0x7fc00000", "0x7f800000",
  "0xff800000", "0x7f7fffff", "0x00000001", "0x4f000000", "0x5f000000", "0x3f000000", "0xcf000000"];
const F64 = ["0x0000000000000000", "0x8000000000000000", "0x3ff0000000000000", "0xbff0000000000000",
  "0x7ff8000000000000", "0x7ff0000000000000", "0xfff0000000000000", "0x7fefffffffffffff",
  "0x0000000000000001", "0x41e0000000000000", "0x43e0000000000000", "0x3fe0000000000000",
  "0xc1e0000000000000"];
const POOL = { i32: INTS32, i64: INTS64, f32: F32, f64: F64 };
const FIXED = [
  { i32: "0", i64: "0", f32: "0x00000000", f64: "0x0000000000000000" },
  { i32: "1", i64: "1", f32: "0x3f800000", f64: "0x3ff0000000000000" },
  { i32: "-1", i64: "-1", f32: "0xbf800000", f64: "0xbff0000000000000" },
  { i32: "-2147483648", i64: "-9223372036854775808", f32: "0x7fc00000", f64: "0x7ff8000000000000" },
];
function argVectors(params, r) {
  if (params.length === 0) return [[]];
  const vs = FIXED.map((f) => params.map((t) => `${t}:${f[t]}`));
  for (let k = 0; k < 2; k++) vs.push(params.map((t) => `${t}:${r.pick(POOL[t])}`));
  return vs;
}

// ---------------------------------------------------------------- process helpers
/** Run a command in its own process group; on timeout, or when the group's
 * resident memory exceeds `maxRssMB`, kill the whole group (the Lean runner's
 * `lake env lean --run` grandchild included). */
function run(cmd, args, { input, timeout, maxRssMB } = {}) {
  return new Promise((res) => {
    const p = spawn(cmd, args, { cwd: ROOT, detached: true });
    let out = "", err = "", timedOut = false, oom = false;
    const killGroup = () => { try { process.kill(-p.pid, "SIGKILL"); } catch {} };
    const t = timeout ? setTimeout(() => { timedOut = true; killGroup(); }, timeout * 1000) : null;
    const w = maxRssMB ? setInterval(() => {
      const ps = spawnSync("ps", ["-A", "-o", "pgid=,rss="], { encoding: "utf8" });
      let kb = 0;
      for (const l of ps.stdout.split("\n")) {
        const [g, rss] = l.trim().split(/\s+/).map(Number);
        if (g === p.pid) kb += rss;
      }
      if (kb > maxRssMB * 1024) { oom = true; killGroup(); }
    }, 2000) : null;
    p.stdout.on("data", (d) => (out += d));
    p.stderr.on("data", (d) => (err += d));
    p.on("close", (code) => {
      if (t) clearTimeout(t);
      if (w) clearInterval(w);
      res({ code, out, err, timedOut, oom });
    });
    p.stdin.on("error", () => {});
    p.stdin.end(input ?? "");
  });
}
const jsonLines = (s) => s.split("\n").filter((l) => l.startsWith("{")).map((l) => {
  try { return JSON.parse(l); } catch { return { outcome: "error", reason: l }; }
});

// ---------------------------------------------------------------- one module
async function runModule(wasm, dir, r) {
  const rec = { profile: null, size: readFileSync(wasm).length, calls: [], module: null };
  const wt = await run(WASM_TOOLS, ["validate", "--features", "wasm3", wasm]);
  rec.wasmToolsValid = wt.code === 0;
  if (!rec.wasmToolsValid) rec.wasmToolsReason = wt.err.trim().split("\n")[0];
  const ex = spawnSync(wasmLeanBin(), ["exports", wasm], { encoding: "utf8" });
  if (ex.status !== 0) {
    rec.module = ex.stderr.trim().startsWith("UNSUPPORTED") ? "unsupported" : "decode-error";
    rec.moduleReason = ex.stderr.trim().slice(0, 300);
    return rec;
  }
  const sig = JSON.parse(ex.stdout);
  const numeric = (t) => ["i32", "i64", "f32", "f64"].includes(t);
  const names = Object.keys(sig.exports).filter((n) => sig.exports[n].params.every(numeric))
    .sort((a, b) => Number(a.slice(1)) - Number(b.slice(1))).slice(0, opt.maxExports);
  rec.exports = Object.keys(sig.exports).length;
  if (names.length === 0) { rec.module = "no-callable-exports"; return rec; }
  const calls = [];
  for (const n of names) for (const v of argVectors(sig.exports[n].params, r)) calls.push([n, ...v]);
  const input = calls.map((c) => c.join(" ")).join("\n") + "\n";
  writeFileSync(join(dir, "calls.txt"), input);

  const t0 = Date.now();
  const on = (e) => opt.engines.includes(e);
  const lean = on("lean") ? run(process.execPath, [join(HERE, "run-lean.mjs"), wasm, "--batch"],
    { input, timeout: opt.leanTimeout, maxRssMB: opt.leanMaxRss }) : null;
  const batches = BATCH.map((e) => run(process.execPath, [join(HERE, `run-${e}.mjs`), wasm, "--batch"], { input, timeout: 300 }));
  if (lean) lean.then(() => { rec.leanMs = Date.now() - t0; });
  const wtm = [];
  if (on("wasmtime")) {
    for (const c of calls) {
      const x = await run(process.execPath, [join(HERE, "run-wasmtime.mjs"), wasm, ...c], { timeout: 120 });
      wtm.push(x.timedOut ? { outcome: "timeout" } : (jsonLines(x.out)[0] ?? { outcome: "error", reason: x.err.slice(0, 500) }));
    }
    rec.wasmtimeMs = Date.now() - t0;
  }
  const results = {};
  if (lean) {
    const lr = await lean;
    // A batch killed for time or memory: the calls it finished keep their results,
    // the rest are `timeout` / `exhausted` (resource exhaustion of the runner).
    const leanRes = jsonLines(lr.out);
    for (let k = leanRes.length; k < calls.length && (lr.timedOut || lr.oom); k++) {
      leanRes.push(lr.oom ? { outcome: "exhausted", reason: `runner memory above ${opt.leanMaxRss} MB` } : { outcome: "timeout" });
    }
    results.lean = leanRes;
  }
  const brs = await Promise.all(batches);
  BATCH.forEach((e, j) => { results[e] = brs[j].timedOut ? calls.map(() => ({ outcome: "timeout" })) : jsonLines(brs[j].out); });
  if (on("wasmtime")) results.wasmtime = wtm;
  rec.module = "ran";
  for (let k = 0; k < calls.length; k++) {
    const res = Object.fromEntries(opt.engines.map((e) => [e, results[e][k] ?? missing(results[e])]));
    rec.calls.push({ call: calls[k].join(" "), ...judge(res), res });
  }
  return rec;
}

/** A batch that stopped early: its last line is the runner's error (or one
 * module-level outcome, e.g. a failed decode, for every call). */
function missing(rs) {
  const last = rs[rs.length - 1];
  return last && last.outcome !== "values" ? last : { outcome: "error", reason: "missing batch result" };
}

/** Envelope judgement for one call. An engine (not Lean) reporting
 * `unsupported` (a type that cannot cross its JS boundary, or a Wasm feature
 * its feature probe found missing) is left out of the comparison. */
function judge(res) {
  const norm = Object.fromEntries(Object.entries(res).map(([k, v]) => [k, normalizeResult(v)]));
  const runners = Object.keys(res).filter((k) => !(k !== "lean" && res[k].outcome === "unsupported"));
  const ns = runners.map((k) => norm[k]);
  const inconclusive = runners.filter((k) => ["exhausted", "timeout"].includes(res[k].outcome));
  if (inconclusive.length) {
    const rest = runners.filter((k) => !inconclusive.includes(k)).map((k) => norm[k]);
    if (rest.every((n) => n === rest[0])) return { verdict: "inconclusive", why: inconclusive };
  }
  if (ns.every((n) => n === ns[0])) return { verdict: "agree", compared: runners };
  // A JS shell that died on a signal: an engine crash (or an outside OOM kill).
  const crashed = runners.filter((k) => res[k].outcome === "crash");
  if (crashed.length) {
    const rest = runners.filter((k) => !crashed.includes(k)).map((k) => norm[k]);
    if (rest.every((n) => n === rest[0])) return { verdict: "engine-crash", why: crashed };
  }
  if (res.lean?.outcome !== "invalid") {
    const rejects = runners.filter((k) => k !== "lean" && res[k].outcome === "invalid");
    const rest = runners.filter((k) => !rejects.includes(k)).map((k) => norm[k]);
    if (rejects.length && rest.every((n) => n === rest[0])) return { verdict: "engine-reject", why: rejects };
  }
  return { verdict: "DISAGREE" };
}

// ---------------------------------------------------------------- main
function summarize(rec) {
  const v = rec.calls.map((c) => c.verdict);
  const count = (x) => v.filter((y) => y === x).length;
  const outcomes = {};
  // Per engine: calls on which it took part in an agreement / was left out as unsupported.
  const agreedBy = {}, unsupportedBy = {};
  for (const c of rec.calls) {
    const o = c.res[opt.engines[0]].outcome; outcomes[o] = (outcomes[o] ?? 0) + 1;
    for (const e of c.compared ?? []) agreedBy[e] = (agreedBy[e] ?? 0) + 1;
    for (const [e, r] of Object.entries(c.res)) if (e !== "lean" && r.outcome === "unsupported") unsupportedBy[e] = (unsupportedBy[e] ?? 0) + 1;
  }
  return { outcomes, agree: count("agree"), inconclusive: count("inconclusive"), engineReject: count("engine-reject"), engineCrash: count("engine-crash"),
    disagree: count("DISAGREE"), agreedBy, unsupportedBy };
}

if (opt.replay) {
  const dir = join(opt.out, "replay", basename(opt.replay, ".wasm"));
  mkdirSync(dir, { recursive: true });
  const rec = await runModule(opt.replay, dir, rng(`replay/${opt.replay}`));
  for (const c of rec.calls) console.log(`${c.verdict.padEnd(12)} ${c.call}\n    ${JSON.stringify(c.res)}`);
  console.log(JSON.stringify({ module: rec.module, moduleReason: rec.moduleReason, ...summarize(rec) }));
  process.exit(rec.calls.some((c) => c.verdict === "DISAGREE") ? 1 : 0);
}

mkdirSync(join(opt.out, "cases"), { recursive: true });
const resultsFile = join(opt.out, "results.jsonl");
// Case indices: --start/--count, or an explicit --cases list (e.g. to re-run
// inconclusive cases with a smaller --smith-fuel: the seed, and so the module up
// to its fuel constant, is a function of the index alone).
const todo = opt.cases ?? Array.from({ length: opt.count }, (_, k) => opt.start + k);
async function worker() {
  while (todo.length) {
    const i = todo.shift();
    const dir = join(opt.out, "cases", String(i).padStart(5, "0"));
    mkdirSync(dir, { recursive: true });
    const r = rng(`${opt.seedBase}/${i}`);
    const profile = profileFor(i);
    const seed = prngBytes(`${opt.seedBase}/${i}/seed`, 512 + r.below(3585));
    writeFileSync(join(dir, "seed.bin"), seed);
    writeFileSync(join(dir, "shape.wasm"), exportShape(r, profile));
    const smithArgs = ["smith", join(dir, "seed.bin"), "-o", join(dir, "raw.wasm"), "--ensure-termination",
      "--exports", join(dir, "shape.wasm"),
      "--fuel", String(opt.smithFuel), "--canonicalize-nans", String(opt.canonNans),
      "--disallow-traps", String(r.below(2) === 0),
      ...BASE, ...OFF, ...PROFILES[profile]];
    writeFileSync(join(dir, "smith-args.json"), JSON.stringify(smithArgs));
    const sm = await run(WASM_TOOLS, smithArgs);
    let rec;
    if (sm.code !== 0) {
      rec = { module: "smith-failed", moduleReason: sm.err.trim().slice(0, 300), calls: [] };
    } else {
      writeFileSync(join(dir, "m.wasm"), sanitizeExports(readFileSync(join(dir, "raw.wasm"))));
      rec = await runModule(join(dir, "m.wasm"), dir, r);
    }
    rec.profile = profile;
    rec.case = i;
    const s = summarize(rec);
    const interesting = s.disagree || s.engineReject || s.engineCrash || s.inconclusive || !rec.wasmToolsValid ||
      !["ran", "no-callable-exports"].includes(rec.module);
    writeFileSync(join(dir, "result.json"), JSON.stringify(rec, null, 1));
    if (!interesting) for (const f of ["raw.wasm", "calls.txt", "result.json"]) rmSync(join(dir, f), { force: true });
    appendFileSync(resultsFile, JSON.stringify({ case: i, profile, module: rec.module, moduleReason: rec.moduleReason,
      wasmToolsValid: rec.wasmToolsValid, exports: rec.exports, leanMs: rec.leanMs, wasmtimeMs: rec.wasmtimeMs, ...s,
      disagreements: rec.calls.filter((c) => c.verdict !== "agree") }) + "\n");
    console.log(`case ${i} ${profile} ${rec.module} agree=${s.agree} inconcl=${s.inconclusive} reject=${s.engineReject} crash=${s.engineCrash} DISAGREE=${s.disagree}`);
  }
}
await Promise.all(Array.from({ length: opt.jobs }, worker));
