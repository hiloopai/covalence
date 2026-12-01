// Execute the exports of a Wasm module on a list of calls and print one line per call.
//
//   node tools/binaryen-lean/exec.mjs [--engine node|wasmtime] module.wasm calls.txt
//   node tools/binaryen-lean/exec.mjs [--engine node|wasmtime] module.wasm --auto
//
// calls.txt: one call per line, `export arg...`, arguments typed `i32:V`, `i64:V`,
// `f32:V` or `f64:V` (decimal, may be negative). Blank lines and `#` comments are
// ignored. Every line runs in a fresh instance, so globals do not leak between
// lines; a line `a args ; b args ; ...` is a **session**: its calls run in order in
// one instance (stateful tests: a global bumped twice must read 2, not 1).
//
// `--auto` generates the calls itself: for every exported function whose parameters
// are all numeric, a few argument vectors (all 0, all 1, all -1, 7/-3/100 mixed).
// The export signatures come from a small reader of the type, import, function and
// export sections; modules it cannot read get no calls.
//
// Engines:
// * `node` (default): V8 in process. Every imported function is stubbed: it records
//   its arguments in the output (so host-visible effects are compared too) and
//   returns 0 of the right kind.
// * `wasmtime`: `wasmtime run --invoke` per call, with `-W unknown-imports-default`
//   (imported functions return default values; host calls are not observable) and a
//   10 s time limit per call. The CLI cannot keep an instance between invocations, so
//   session lines print `session: unsupported` (identically for every variant).
//
// Output lines: `export(args) = v1,v2` | `export(args) = trap: message` (Wasm traps
// only) | `export(args) = error: message` (any other exception, never erased), followed by
// ` host=[...]` when imports were called (node only); session lines join their calls
// with ` ; `.
import { readFileSync } from "node:fs";
import { spawnSync } from "node:child_process";

const argv = process.argv.slice(2);
let engine = "node";
if (argv[0] === "--engine") { engine = argv[1]; argv.splice(0, 2); }
const [wasmPath, callsPath] = argv;
if (!wasmPath || !callsPath || !["node", "wasmtime"].includes(engine)) {
  console.error("usage: node exec.mjs [--engine node|wasmtime] module.wasm (calls.txt | --auto)");
  process.exit(2);
}
const bytes = readFileSync(wasmPath);

// ---------------------------------------------------------------------------
// Export signatures from the binary (for --auto).

const NUM = { 0x7f: "i32", 0x7e: "i64", 0x7d: "f32", 0x7c: "f64" };

function signatures(b) {
  let p = 8;
  const u = () => { let r = 0n, s = 0n, x; do { x = b[p++]; r |= BigInt(x & 0x7f) << s; s += 7n; } while (x & 0x80); return Number(r); };
  const name = () => { const n = u(); const s = b.subarray(p, p + n).toString("utf8"); p += n; return s; };
  const valtype = () => { const t = b[p++]; if (t === 0x63 || t === 0x64) u(); return NUM[t] ?? "ref"; };
  const limits = () => { const f = b[p++]; u(); if (f & 1) u(); };
  const types = []; // per type index: {params, results} or null for non-function types
  const funcs = []; // per function index: type index
  const exports = [];
  const comptype = () => {
    const k = b[p++];
    if (k === 0x60) {
      const params = Array.from({ length: u() }, valtype);
      const results = Array.from({ length: u() }, valtype);
      return { params, results };
    }
    if (k === 0x5f) { for (let n = u(); n > 0; n--) { if (b[p] === 0x78 || b[p] === 0x77) p++; else valtype(); p++; } return null; }
    if (k === 0x5e) { if (b[p] === 0x78 || b[p] === 0x77) p++; else valtype(); p++; return null; }
    throw new Error(`comptype ${k}`);
  };
  const subtype = () => {
    if (b[p] === 0x50 || b[p] === 0x4f) { p++; for (let n = u(); n > 0; n--) u(); }
    types.push(comptype());
  };
  while (p < b.length) {
    const id = b[p++]; const size = u(); const end = p + size;
    if (id === 1) {
      for (let n = u(); n > 0; n--) {
        if (b[p] === 0x4e) { p++; for (let k = u(); k > 0; k--) subtype(); } else subtype();
      }
    } else if (id === 2) {
      for (let n = u(); n > 0; n--) {
        name(); name();
        const kind = b[p++];
        if (kind === 0) funcs.push(u());
        else if (kind === 1) { valtype(); limits(); }
        else if (kind === 2) limits();
        else if (kind === 3) { valtype(); p++; }
        else if (kind === 4) { p++; u(); }
        else throw new Error(`import kind ${kind}`);
      }
    } else if (id === 3) {
      for (let n = u(); n > 0; n--) funcs.push(u());
    } else if (id === 7) {
      for (let n = u(); n > 0; n--) { const nm = name(); const kind = b[p++]; const idx = u(); if (kind === 0) exports.push([nm, idx]); }
    }
    p = end;
  }
  return exports.map(([nm, idx]) => ({ name: nm, type: types[funcs[idx]] })).filter((e) => e.type);
}

function autoCalls() {
  let sigs;
  try { sigs = signatures(bytes); } catch { return []; }
  const lines = [];
  for (const { name, type } of sigs) {
    if (!type.params.every((t) => Object.values(NUM).includes(t))) continue;
    if (/\s|;/.test(name) || name === "") continue;
    const vectors = type.params.length === 0 ? [[]] :
      [[0], [1], [-1], [7, -3, 100]].map((seed) => type.params.map((_, i) => seed[i % seed.length]));
    for (const v of vectors) lines.push([name, ...v.map((x, i) => `${type.params[i]}:${x}`)].join(" "));
  }
  return lines;
}

// ---------------------------------------------------------------------------
// Engines.

const parseArg = (a) => {
  const [ty, v] = a.split(":");
  if (ty === "i64") return BigInt(v);
  if (ty === "i32") return Number(v) | 0;
  if (ty === "f64" || ty === "f32") return Number(v);
  throw new Error(`bad argument ${a}`);
};

const show = (r) => r === undefined ? "" : Array.isArray(r) ? r.map(String).join(",") : String(r);

function nodeEngine() {
  let mod;
  try { mod = new WebAssembly.Module(bytes); } catch (e) { return () => `compile error: ${e.message}`; }
  let hostLog = [];
  const imports = {};
  for (const imp of WebAssembly.Module.imports(mod)) {
    if (imp.kind !== "function") continue;
    imports[imp.module] ??= {};
    imports[imp.module][imp.name] = (...args) => {
      hostLog.push(`${imp.module}.${imp.name}(${args.map(String).join(",")})`);
      return 0;
    };
  }
  return (calls) => {
    hostLog = [];
    let inst;
    try { inst = new WebAssembly.Instance(mod, imports); } catch (e) { return `instantiate: ${e.message}`; }
    const outs = calls.map(([name, ...rawArgs]) => {
      let out;
      try {
        const f = inst.exports[name];
        if (typeof f !== "function") throw new Error(`no export ${name}`);
        out = show(f(...rawArgs.map(parseArg)));
      } catch (e) {
        // Only Wasm traps are erased by run-diff.sh; host-side errors (RangeError stack
        // overflow, a missing export, a type error) are reported verbatim.
        out = e instanceof WebAssembly.RuntimeError ? `trap: ${e.message}` : `error: ${String(e)}`;
      }
      return `${name}(${rawArgs.join(",")}) = ${out}`;
    });
    const host = hostLog.length ? ` host=[${hostLog.join(";")}]` : "";
    return outs.join(" ; ") + host;
  };
}

function wasmtimeEngine() {
  const exe = process.env.WASMTIME ?? "wasmtime";
  const flags = ["-W", "unknown-imports-default=y", "-W", "exceptions=y", "-W", "tail-call=y",
    "-W", "nan-canonicalization=y", "-C", "cache=n"];
  return (calls) => {
    if (calls.length !== 1) return `session: unsupported`;
    const [name, ...rawArgs] = calls[0];
    const args = rawArgs.map((a) => a.split(":")[1]);
    const r = spawnSync(exe, ["run", ...flags, "--invoke", name, wasmPath, ...args],
      { encoding: "utf8", timeout: 10000 });
    let out;
    if (r.error?.code === "ETIMEDOUT" || r.signal) out = "timeout";
    else if (r.status === 0) out = r.stdout.trim().split("\n").filter((l) => l !== "").join(",");
    else {
      const m = r.stderr.match(/wasm trap: ([^\n]*)/);
      out = m ? `trap: ${m[1]}` : `error: ${r.stderr.split("\n").find((l) => /^Error|error:/.test(l)) ?? r.stderr.trim().split("\n")[0]}`;
    }
    return `${name}(${rawArgs.join(",")}) = ${out}`;
  };
}

const lines = callsPath === "--auto" ? autoCalls() :
  readFileSync(callsPath, "utf8").split("\n").map((l) => l.trim()).filter((l) => l && !l.startsWith("#"));
const runLine = engine === "node" ? nodeEngine() : wasmtimeEngine();
for (const line of lines) {
  const calls = line.split(";").map((c) => c.trim().split(/\s+/)).filter((c) => c[0]);
  console.log(runLine(calls));
}
