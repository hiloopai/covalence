#!/usr/bin/env node
// Official-testsuite harness (#632): run WebAssembly `.wast` scripts through
// Silmaril's Core 3.0 pipeline and compare with the expected results.
//
// Usage:
//   node tools/wasm-lean/testsuite.mjs <suite>/test/core [--only REGEX] [--jobs N]
//        [--out DIR] [--report FILE.md] [--fuel N] [--retry-fuel N] [--exhaust-fuel N] [--timeout SECONDS]
//
// Per `.wast` file:
//  1. `wasm-tools json-from-wast` splits it into modules (.wasm) and commands;
//  2. every binary module is decoded by `wasm-lean --ns M<k>` into one generated
//     Lean file (`.lake/wasm-lean-suite/<name>/Gen.lean`), with a plan of script
//     commands (`plan.jsonl`, see `Silmaril/Wasm/Conformance/Script.lean`);
//  3. `lake env lean --run Gen.lean plan.jsonl` replays the script against one
//     persistent store (registration, imports, state) and prints one result per
//     command; a crash restarts the replay with the crashing command skipped;
//  4. results are matched against the expectations here: NaN classes
//     (`nan:canonical`, `nan:arithmetic`), per-lane v128 results, `either`,
//     reference kinds (null, `ref.func`, `ref.extern N`, `ref.host N`, struct, ...).
//     Traps are compared by outcome only (no message text).
//
// Statuses: pass, fail, unsupported (front end rejected the module as outside
// Core 3.0, or the action depends on such a module), blocked (depends on a
// module our pipeline failed to instantiate), skipped (crashed/timeout).
// `assert_malformed` on text modules is a text-format check (wat crate) and is
// reported separately. Writes `<out>/results.json` and `<out>/summary.json`.
import { spawn, spawnSync } from "node:child_process";
import { mkdirSync, readFileSync, readdirSync, statSync, writeFileSync } from "node:fs";
import { join, relative, resolve } from "node:path";
import { ROOT, TOOLS_BIN, wasmLeanBin } from "./common.mjs";

const argv = process.argv.slice(2);
const opt = { only: null, jobs: 4, out: join(ROOT, ".lake", "wasm-lean-suite"), fuel: 10_000_000, retryFuel: 100_000_000,
  exhaustFuel: 3000, timeout: 3600, suite: null };
for (let i = 0; i < argv.length; i++) {
  const a = argv[i];
  if (a === "--only") opt.only = new RegExp(argv[++i]);
  else if (a === "--jobs") opt.jobs = Number(argv[++i]);
  else if (a === "--out") opt.out = resolve(argv[++i]);
  else if (a === "--fuel") opt.fuel = Number(argv[++i]);
  else if (a === "--report") opt.report = resolve(argv[++i]);
  else if (a === "--retry-fuel") opt.retryFuel = Number(argv[++i]);
  else if (a === "--exhaust-fuel") opt.exhaustFuel = Number(argv[++i]);
  else if (a === "--timeout") opt.timeout = Number(argv[++i]);
  else opt.suite = resolve(a);
}
if (!opt.suite) {
  console.error("usage: testsuite.mjs <suite>/test/core [--only REGEX] [--jobs N] [--out DIR] [--fuel N] [--timeout S]");
  process.exit(64);
}
const WASM_TOOLS = process.env.WASM_TOOLS ?? join(TOOLS_BIN, "wasm-tools");
const LAKE = process.env.LAKE ?? "lake";
const BIN = wasmLeanBin();
mkdirSync(opt.out, { recursive: true });

function walk(d) {
  return readdirSync(d).sort().flatMap((n) => {
    const p = join(d, n);
    return statSync(p).isDirectory() ? walk(p) : n.endsWith(".wast") ? [p] : [];
  });
}

// ---------------------------------------------------------------- values

const W = { i8: 8, i16: 16, i32: 32, i64: 64, f32: 32, f64: 64 };
const u = (v, w) => BigInt.asUintN(w, BigInt(v));
const hexw = (b, w) => "0x" + b.toString(16).padStart(w / 4, "0");

function laneBits(e) {
  const w = W[e.lane_type];
  let bits = 0n;
  e.value.forEach((v, i) => { bits |= u(v, w) << BigInt(i * w); });
  return bits;
}

/** A plan argument string for a JSON value (`Script.parseArgS`). */
function argString(a) {
  switch (a.type) {
    case "i32": case "i64": case "f32": case "f64":
      return `${a.type}:${hexw(u(a.value, W[a.type]), W[a.type])}`;
    case "v128": return `v128:${hexw(laneBits(a), 128)}`;
    case "externref": return a.value === "null" ? "ref:null" : `ref:extern:${a.value}`;
    case "anyref": return a.value === "null" ? "ref:null" : `ref:host:${a.value}`;
    default:
      if (a.value === "null" || a.value === undefined) return "ref:null";
      throw new Error(`unsupported argument ${JSON.stringify(a)}`);
  }
}

function floatMatches(exp, bits, w) {
  const expW = w === 32 ? 8 : 11, mantW = w - 1 - expW;
  const expMask = ((1n << BigInt(expW)) - 1n) << BigInt(mantW);
  const mant = bits & ((1n << BigInt(mantW)) - 1n);
  const isNaN = (bits & expMask) === expMask && mant !== 0n;
  const quiet = 1n << BigInt(mantW - 1);
  if (exp === "nan:canonical") return isNaN && mant === quiet;
  if (exp === "nan:arithmetic") return isNaN && (mant & quiet) !== 0n;
  return bits === u(exp, w);
}

function refMatches(e, got) {
  if (!got.startsWith("ref:")) return false;
  const r = got.slice(4);
  const nullTypes = ["refnull", "nullref", "nullfuncref", "nullexternref", "nullexnref"];
  if (nullTypes.includes(e.type) || e.value === "null") return r === "null";
  if (e.value !== undefined) {
    if (e.type === "externref") return r === `extern:host:${e.value}`;
    if (e.type === "anyref") return r === `host:${e.value}`;
    if (e.type === "funcref") return r.startsWith("func:");
    return false;
  }
  const kind = r.split(":")[0];
  switch (e.type) {
    case "funcref": return kind === "func";
    case "externref": return kind === "extern";
    case "exnref": return kind === "exn";
    case "anyref": return ["struct", "array", "i31", "host"].includes(kind);
    case "eqref": return ["struct", "array", "i31"].includes(kind);
    case "structref": return kind === "struct";
    case "arrayref": return kind === "array";
    case "i31ref": return kind === "i31";
    default: return false;
  }
}

function valueMatches(e, got) {
  if (e.type === "either") return e.values.some((alt) => valueMatches(alt, got));
  const [t, ...rest] = got.split(":");
  const v = rest.join(":");
  switch (e.type) {
    case "i32": case "i64": return t === e.type && BigInt(v) === u(e.value, W[t]);
    case "f32": case "f64": return t === e.type && floatMatches(e.value, BigInt(v), W[t]);
    case "v128": {
      if (t !== "v128") return false;
      const w = W[e.lane_type], bits = BigInt(v), mask = (1n << BigInt(w)) - 1n;
      return e.value.every((lv, i) => {
        const lane = (bits >> BigInt(i * w)) & mask;
        return e.lane_type[0] === "f" ? floatMatches(lv, lane, w) : lane === u(lv, w);
      });
    }
    default: return refMatches(e, got);
  }
}

function showExpected(e) {
  if (e.type === "either") return "either(" + e.values.map(showExpected).join(" | ") + ")";
  if (e.type === "v128") return `v128:${e.lane_type}[${e.value.join(",")}]`;
  return e.value === undefined ? e.type : `${e.type}:${e.value}`;
}

// ---------------------------------------------------------------- one file

/** Blank out (keeping line numbers) the top-level form of a `.wast` text that
 * contains line `line`; returns its start line and head keyword. */
function blankForm(text, line) {
  let depth = 0, start = -1, ln = 1, startLine = 0;
  for (let i = 0; i < text.length; i++) {
    const ch = text[i];
    if (ch === "\n") { ln++; continue; }
    if (ch === ";" && text[i + 1] === ";") { while (i < text.length && text[i] !== "\n") i++; i--; continue; }
    if (ch === "(" && text[i + 1] === ";") {
      let d = 0;
      for (; i < text.length; i++) {
        if (text[i] === "\n") ln++;
        else if (text[i] === "(" && text[i + 1] === ";") { d++; i++; }
        else if (text[i] === ";" && text[i + 1] === ")") { if (--d === 0) { i++; break; } i++; }
      }
      continue;
    }
    if (ch === '"') {
      for (i++; i < text.length && text[i] !== '"'; i++) { if (text[i] === "\\") i++; else if (text[i] === "\n") ln++; }
      continue;
    }
    if (ch === "(") { if (depth++ === 0) { start = i; startLine = ln; } }
    else if (ch === ")" && --depth === 0) {
      if (startLine <= line && line <= ln) {
        const head = text.slice(start + 1).match(/^\s*([\w.]+)/)?.[1] ?? "?";
        const blank = text.slice(start, i + 1).replace(/[^\n]/g, " ");
        return { text: text.slice(0, start) + blank + text.slice(i + 1), line: startLine, head };
      }
    }
  }
  return null;
}

function decode(wasmPath, ns) {
  const r = spawnSync(BIN, ["--ns", ns, wasmPath], { encoding: "utf8", maxBuffer: 1 << 30 });
  if (r.status === 0) return { ok: true, lean: r.stdout };
  const msg = (r.stderr ?? "").trim();
  if (msg.startsWith("UNSUPPORTED:")) return { ok: false, kind: "unsupported", msg: msg.slice(12).trim() };
  if (msg.startsWith("MALFORMED:")) return { ok: false, kind: "malformed", msg: msg.slice(10).trim() };
  return { ok: false, kind: "error", msg };
}

function textMalformedCheck(watPath) {
  const tmp = watPath + ".bin";
  const r = spawnSync(BIN, ["wat2wasm", watPath, "-o", tmp], { encoding: "utf8" });
  if (r.status !== 0) return { status: "pass", got: "text rejected" };
  const d = decode(tmp, "X");
  if (!d.ok && d.kind === "malformed") return { status: "pass", got: "binary rejected: " + d.msg };
  return { status: "fail", got: d.ok ? "accepted" : `${d.kind}: ${d.msg}` };
}

function runLean(dir, skip) {
  return new Promise((res) => {
    const args = ["env", "lean", "--run", join(dir, "Gen.lean"), join(dir, "plan.jsonl")];
    if (skip.length) args.push("--skip", skip.join(","));
    const p = spawn(LAKE, args, { cwd: ROOT });
    const lines = [];
    let buf = "", err = "";
    p.stdout.on("data", (d) => {
      buf += d;
      let k;
      while ((k = buf.indexOf("\n")) >= 0) { lines.push(buf.slice(0, k)); buf = buf.slice(k + 1); }
    });
    p.stderr.on("data", (d) => { if (err.length < 1 << 16) err += d; });
    const timer = setTimeout(() => p.kill("SIGKILL"), opt.timeout * 1000);
    p.on("close", (code, sig) => {
      clearTimeout(timer);
      if (buf) lines.push(buf);
      res({ code, sig, lines, err });
    });
  });
}

async function runFile(wast, fuelMain = opt.fuel) {
  const rel = relative(opt.suite, wast);
  const name = rel.replace(/\//g, "__").replace(/\.wast$/, "");
  const dir = join(opt.out, name);
  mkdirSync(dir, { recursive: true });
  const t0 = Date.now();
  const records = [];
  const rec = (c, status, extra = {}) => records.push({ file: rel, line: c.line, cmd: c.type, status, ...extra });

  // Split the script. If `json-from-wast` cannot parse a top-level form (e.g.
  // `gc/type-subtyping.wast`'s multiple-supertype module, which the wat crate
  // cannot express), blank that form out and record it as unsupported.
  let text = readFileSync(wast, "utf8");
  let src = wast;
  for (let tries = 0; ; tries++) {
    const j = spawnSync(WASM_TOOLS, ["json-from-wast", src, "-o", join(dir, "script.json"), "--wasm-dir", dir],
      { encoding: "utf8" });
    if (j.status === 0) break;
    const m = j.stderr.match(/--> .*:(\d+):\d+/);
    const cut = m && tries < 20 ? blankForm(text, Number(m[1])) : null;
    if (!cut) {
      return { file: rel, error: `json-from-wast: ${j.stderr.trim().split("\n")[0]}`, records, ms: Date.now() - t0 };
    }
    text = cut.text;
    rec({ line: cut.line, type: cut.head }, "unsupported",
      { got: `json-from-wast cannot parse: ${j.stderr.trim().split("\n")[0]}`, frontend: true });
    src = join(dir, "patched.wast");
    writeFileSync(src, text);
  }
  const script = JSON.parse(readFileSync(join(dir, "script.json"), "utf8"));

  // Decode modules, build the generated Lean file and the plan.
  const frags = [], modKeys = [], decoded = new Map();
  const getMod = (fname) => {
    if (decoded.has(fname)) return decoded.get(fname);
    const ns = `M${decoded.size}`;
    const d = decode(join(dir, fname), ns);
    if (d.ok) { frags.push(d.lean); modKeys.push([fname, ns]); }
    decoded.set(fname, d);
    return d;
  };
  const plan = [];      // plan lines
  const pending = [];   // {planIndex, cmd, kind, ...} awaiting Lean results
  const modStatus = new Map(); // module name (or "") -> "ok" | "unsupported" | "blocked"
  const push = (obj, meta) => { pending.push({ i: plan.length, ...meta }); plan.push(JSON.stringify(obj)); };
  const binName = (c) => c.binary_filename ?? c.filename;

  for (const c of script.commands) {
    switch (c.type) {
      case "module": case "module_definition": {
        const fname = binName(c);
        const d = getMod(fname);
        const nm = c.name ?? null;
        if (!d.ok) {
          const st = d.kind === "unsupported" ? "unsupported" : "fail";
          rec(c, st, { got: `${d.kind}: ${d.msg}`, module: fname, frontend: true });
          if (c.type === "module") {
            push({ op: "unavail", ...(nm ? { name: nm } : {}) }, { c, kind: "internal" });
            modStatus.set("", st === "unsupported" ? "unsupported" : "blocked");
          }
          if (nm) modStatus.set(nm, st === "unsupported" ? "unsupported" : "blocked");
        } else if (c.type === "module") {
          push({ op: "module", mod: fname, ...(nm ? { name: nm } : {}), fuel: fuelMain }, { c, kind: "module", fname, nm });
        } else {
          push({ op: "moduledef", mod: fname, name: nm }, { c, kind: "moduledef", fname, nm });
        }
        break;
      }
      case "module_instance":
        push({ op: "instance", module: c.module, ...(c.instance ? { instance: c.instance } : {}), fuel: fuelMain },
          { c, kind: "instance", nm: c.instance ?? null, def: c.module });
        break;
      case "register":
        push({ op: "register", as: c.as, ...(c.name ? { name: c.name } : {}) }, { c, kind: "register", nm: c.name ?? "" });
        break;
      case "assert_return": case "assert_trap": case "assert_exhaustion": case "assert_exception": case "action": {
        const a = c.action;
        let args;
        try { args = (a.args ?? []).map(argString); } catch (e) { rec(c, "fail", { got: `harness: ${e.message}` }); break; }
        const fuel = c.type === "assert_exhaustion" ? opt.exhaustFuel : fuelMain;
        const obj = a.type === "get"
          ? { op: "get", field: a.field, ...(a.module ? { module: a.module } : {}) }
          : { op: "invoke", field: a.field, args, fuel, ...(a.module ? { module: a.module } : {}) };
        push(obj, { c, kind: "action", nm: a.module ?? "" });
        break;
      }
      case "assert_invalid": {
        const fname = binName(c);
        const d = getMod(fname);
        if (!d.ok) {
          if (d.kind === "unsupported") rec(c, "unsupported", { got: d.msg, module: fname, frontend: true });
          else rec(c, "fail", { got: `decoder ${d.kind}: ${d.msg}`, module: fname, frontend: true, expected: c.text });
        } else push({ op: "validate", mod: fname }, { c, kind: "invalid", fname });
        break;
      }
      case "assert_unlinkable": case "assert_uninstantiable": {
        const fname = binName(c);
        const d = getMod(fname);
        if (!d.ok) rec(c, d.kind === "unsupported" ? "unsupported" : "fail",
          { got: `decoder ${d.kind}: ${d.msg}`, module: fname, frontend: true });
        else push({ op: "instantiate", mod: fname, fuel: fuelMain }, { c, kind: c.type, fname });
        break;
      }
      case "assert_malformed": {
        if (c.module_type === "text") {
          const r = textMalformedCheck(join(dir, c.filename));
          rec(c, r.status, { got: r.got, expected: c.text, text: true, module: c.filename });
        } else {
          const d = getMod(c.filename);
          if (!d.ok && d.kind === "malformed") rec(c, "pass", { got: d.msg, module: c.filename, frontend: true });
          else if (!d.ok && d.kind === "unsupported") rec(c, "unsupported", { got: d.msg, module: c.filename, frontend: true });
          else rec(c, "fail", { got: d.ok ? "decoded" : `${d.kind}: ${d.msg}`, expected: c.text, module: c.filename, frontend: true });
        }
        break;
      }
      default:
        rec(c, "fail", { got: `harness: unknown command ${c.type}` });
    }
  }

  // The generated Lean file.
  const gen = [
    "-- Generated by tools/wasm-lean/testsuite.mjs. Do not edit.",
    "import Silmaril.Wasm.Conformance.Script", "",
    "set_option maxRecDepth 100000", "set_option maxHeartbeats 0", "",
    "open Silmaril.Wasm", "", ...frags, "",
    "def mods : List (String × Silmaril.Wasm.Module) := [" +
      modKeys.map(([f, ns]) => `(${JSON.stringify(f)}, ${ns}.testModule)`).join(", ") + "]", "",
    "def main (args : List String) : IO UInt32 :=",
    "  Silmaril.Wasm.Conformance.Script.scriptMain mods args", "",
  ].join("\n");
  writeFileSync(join(dir, "Gen.lean"), gen);
  writeFileSync(join(dir, "plan.jsonl"), plan.join("\n") + "\n");

  // Run, restarting past crashes.
  const results = new Array(plan.length);
  const skip = [];
  let crashes = 0, note = null;
  while (plan.length) {
    const r = await runLean(dir, skip);
    let got = 0;
    for (const l of r.lines) {
      if (!l.startsWith('{"i":')) continue;
      try { const o = JSON.parse(l); results[o.i] = o.r; got = Math.max(got, o.i + 1); } catch { /* partial line */ }
    }
    const next = results.findIndex((x) => x === undefined);
    if (next < 0) break;
    if (got === 0 && r.lines.every((l) => !l.startsWith('{"i":'))) {
      // Nothing ran: elaboration failure or a crash before/at the first command.
      const elab = (r.lines.join("\n") + r.err).match(/error:.*$/m);
      if (elab && !r.sig) { note = `Gen.lean failed: ${(r.lines.join("\n") + r.err).slice(0, 1500)}`; break; }
    }
    if (r.sig === "SIGKILL" && !r.code) { note = `timeout after ${opt.timeout}s at plan command ${next}`; break; }
    results[next] = { outcome: "crash", reason: `${r.sig ?? "exit " + r.code}: ${r.err.trim().slice(-300)}` };
    skip.push(next);
    if (++crashes > 25) { note = "too many crashes"; break; }
  }

  // Match results.
  for (const p of pending) {
    const c = p.c;
    const r = results[p.i];
    if (p.kind === "internal") continue;
    if (!r) { rec(c, "skipped", { got: note ?? "no result" }); continue; }
    if (r.outcome === "crash" || r.outcome === "skipped") { rec(c, "skipped", { got: `${r.outcome}: ${r.reason ?? ""}` }); continue; }
    const got = r.outcome === "values" ? r.values.join(" ") : r.outcome + (r.reason ? ` (${r.reason})` : "");
    const base = { got, ...(c.action ? { field: c.action.field, args: (c.action.args ?? []).map(showExpected) } : {}) };
    switch (p.kind) {
      case "module": case "instance": {
        const ok = r.outcome === "ok";
        rec(c, ok ? "pass" : "fail", { ...base, module: p.fname ?? p.def });
        const st = ok ? "ok" : "blocked";
        if (p.kind === "module") modStatus.set("", st);
        if (p.nm) modStatus.set(p.nm, st);
        if (p.kind === "instance") modStatus.set("", st);
        break;
      }
      case "moduledef": if (p.nm) modStatus.set(p.nm, "ok"); rec(c, "pass", base); break;
      case "register": case "action": {
        const ms = modStatus.get(p.nm);
        if (r.outcome === "unsupported" && /unavailable/.test(r.reason ?? "") && ms && ms !== "ok") {
          rec(c, ms, base);
          break;
        }
        if (p.kind === "register") { rec(c, r.outcome === "ok" ? "pass" : "fail", base); break; }
        let pass;
        switch (c.type) {
          case "assert_return":
            pass = r.outcome === "values" && r.values.length === c.expected.length &&
              c.expected.every((e, k) => valueMatches(e, r.values[k]));
            base.expected = c.expected.map(showExpected).join(" ");
            break;
          case "action": pass = r.outcome === "values"; break;
          case "assert_trap": pass = r.outcome === "trap"; base.expected = `trap (${c.text})`; break;
          case "assert_exhaustion": pass = r.outcome === "exhausted"; base.expected = `exhaustion (${c.text})`; break;
          case "assert_exception": pass = r.outcome === "exception"; base.expected = "exception"; break;
        }
        rec(c, pass ? "pass" : "fail", base);
        break;
      }
      case "invalid":
        rec(c, r.outcome === "invalid" ? "pass" : "fail", { ...base, expected: `invalid (${c.text})`, module: p.fname });
        break;
      case "assert_unlinkable":
        rec(c, r.outcome === "unlinkable" ? "pass" : "fail", { ...base, expected: `unlinkable (${c.text})`, module: p.fname });
        break;
      case "assert_uninstantiable":
        rec(c, r.outcome === "trap" || r.outcome === "exception" ? "pass" : "fail",
          { ...base, expected: `uninstantiable (${c.text})`, module: p.fname });
        break;
    }
  }
  records.sort((a, b) => a.line - b.line);
  return { file: rel, records, note, crashes, fuel: fuelMain, ms: Date.now() - t0 };
}

// ---------------------------------------------------------------- driver

const files = walk(opt.suite).filter((f) => !opt.only || opt.only.test(relative(opt.suite, f)));
const out = [];
let next = 0, done = 0;
async function worker() {
  while (next < files.length) {
    const f = files[next++];
    let r;
    try {
      r = await runFile(f);
      // Out of fuel on a non-exhaustion command: rerun the file once with more fuel.
      if (opt.retryFuel > opt.fuel &&
          r.records.some((x) => x.cmd !== "assert_exhaustion" && /^exhausted/.test(x.got ?? ""))) {
        r = await runFile(f, opt.retryFuel);
      }
    } catch (e) { r = { file: relative(opt.suite, f), error: String(e.stack ?? e), records: [] }; }
    out.push(r);
    const cnt = (s) => r.records.filter((x) => x.status === s && !x.text).length;
    console.error(`[${++done}/${files.length}] ${r.file}: pass ${cnt("pass")} fail ${cnt("fail")} unsup ${cnt("unsupported")} blocked ${cnt("blocked")} skipped ${cnt("skipped")} (${(r.ms / 1000).toFixed(0)}s)${r.note ? " NOTE " + r.note.slice(0, 200) : ""}${r.error ? " ERROR " + r.error.slice(0, 200) : ""}`);
    writeFileSync(join(opt.out, "results.json"), JSON.stringify(out, null, 0));
  }
}
await Promise.all(Array.from({ length: Math.max(1, opt.jobs) }, worker));
out.sort((a, b) => a.file.localeCompare(b.file));
const summary = { files: [], totals: {}, byCommand: {} };
const tot = summary.totals;
for (const r of out) {
  const row = { file: r.file, note: r.note ?? r.error ?? null, ms: r.ms, fuel: r.fuel };
  for (const x of r.records) {
    const k = x.text ? `text_${x.status}` : x.status;
    row[k] = (row[k] ?? 0) + 1;
    tot[k] = (tot[k] ?? 0) + 1;
    const ck = x.text ? `${x.cmd} (text)` : x.cmd;
    const bc = (summary.byCommand[ck] ??= {});
    bc[x.status] = (bc[x.status] ?? 0) + 1;
  }
  summary.files.push(row);
}
if (opt.report) writeFileSync(opt.report, markdown(summary, out));

/** Markdown tables: totals by command, per-file counts, every non-passing record. */
function markdown(sum, res) {
  const S = ["pass", "fail", "unsupported", "blocked", "skipped"];
  const L = [];
  L.push("| command | " + S.join(" | ") + " |", "|---|" + S.map(() => "---:").join("|") + "|");
  for (const [k, v] of Object.entries(sum.byCommand).sort()) L.push(`| ${k} | ` + S.map((x) => v[x] ?? 0).join(" | ") + " |");
  L.push(`| **total** | ` + S.map((x) => (sum.totals[x] ?? 0) + (sum.totals["text_" + x] ?? 0)).join(" | ") + " |", "");
  L.push("Per file (`text` = text-format `assert_malformed`, checked against the wat crate):", "");
  L.push("| file | pass | fail | unsupported | blocked | skipped | text pass | text fail | time (s) | note |",
    "|---|---:|---:|---:|---:|---:|---:|---:|---:|---|");
  for (const f of sum.files) {
    L.push(`| ${f.file} | ${f.pass ?? 0} | ${f.fail ?? 0} | ${f.unsupported ?? 0} | ${f.blocked ?? 0} | ${f.skipped ?? 0} | ` +
      `${f.text_pass ?? 0} | ${f.text_fail ?? 0} | ${(f.ms / 1000).toFixed(0)} | ` +
      `${[f.fuel && f.fuel !== opt.fuel ? `fuel ${f.fuel}` : "", (f.note ?? "").replace(/\|/g, "/").replace(/\n/g, " ").slice(0, 120)].filter(Boolean).join("; ")} |`);
  }
  L.push("", "Non-passing records:", "");
  L.push("| file:line | command | status | expected | got |", "|---|---|---|---|---|");
  const esc = (t) => String(t ?? "").replace(/\|/g, "/").replace(/\n/g, " ").slice(0, 160);
  for (const r of res) for (const x of r.records) if (x.status !== "pass") {
    L.push(`| ${x.file}:${x.line} | ${x.cmd}${x.field ? ` ${esc(x.field)}` : ""} | ${x.status} | ${esc(x.expected)} | ${esc(x.got)} |`);
  }
  return L.join("\n") + "\n";
}
writeFileSync(join(opt.out, "results.json"), JSON.stringify(out, null, 0));
writeFileSync(join(opt.out, "summary.json"), JSON.stringify(summary, null, 1));
console.error("totals", JSON.stringify(tot));
