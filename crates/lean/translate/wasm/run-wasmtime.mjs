#!/usr/bin/env node
// Wasmtime CLI runner with the same JSON output as run-lean.mjs.
//
// Usage: node tools/wasm-lean/run-wasmtime.mjs <file.wasm|file.wat> <export> [args...]
// Runs `wasmtime run --invoke <export> <file> <args>` with the Wasm 3.0 proposals
// enabled, NaN canonicalization and deterministic relaxed SIMD (to match the
// Lean deterministic profile), and the same grow caps as the Lean runner
// (1 GiB of memory, 10^7 table elements). `spectest` is preloaded from
// spectest.wat when the module imports it.
//
// Limitations of the CLI: arguments and results are decimal, so float NaN
// payloads are not observable (NaNs print as `f32:nan`/`f64:nan`); v128 and
// reference arguments are unsupported.
import { spawnSync } from "node:child_process";
import { join } from "node:path";
import {
  HERE, TOOLS_BIN, binaryOf, emit, f32Bits, f32FromBits, f64Bits, f64FromBits, parseArg, showBits,
  signatures,
} from "./common.mjs";

const WASMTIME = process.env.WASMTIME ?? join(TOOLS_BIN, "wasmtime");
const FLAGS = [
  "-W", "gc=y", "-W", "function-references=y", "-W", "exceptions=y", "-W", "tail-call=y",
  "-W", "memory64=y", "-W", "multi-memory=y", "-W", "simd=y", "-W", "relaxed-simd=y",
  "-W", "extended-const=y", "-W", "bulk-memory=y", "-W", "reference-types=y",
  "-W", "multi-value=y", "-W", "nan-canonicalization=y", "-W", "relaxed-simd-deterministic=y",
  "-W", `max-memory-size=${1 << 30}`, "-W", "max-table-elements=10000000",
];

const [file, name, ...rawArgs] = process.argv.slice(2);
if (!file || !name) {
  console.error("usage: run-wasmtime.mjs <file.wasm|file.wat> <export> [args...]");
  process.exit(64);
}

function floatText(x) {
  if (Number.isNaN(x)) return "NaN";
  if (x === Infinity) return "inf";
  if (x === -Infinity) return "-inf";
  if (Object.is(x, -0)) return "-0";
  return String(x);
}

function toCLI(a) {
  switch (a.type) {
    case "i32": return BigInt.asIntN(32, a.bits).toString();
    case "i64": return BigInt.asIntN(64, a.bits).toString();
    case "f32": return floatText(f32FromBits(a.bits));
    case "f64": return floatText(f64FromBits(a.bits));
    default: throw Object.assign(new Error(`${a.type} arguments are not supported by the wasmtime CLI`), { outcome: "unsupported" });
  }
}

function parseFloatText(s) {
  const t = s.trim().toLowerCase();
  if (t === "nan" || t === "-nan") return NaN;
  if (t === "inf" || t === "infinity") return Infinity;
  if (t === "-inf" || t === "-infinity") return -Infinity;
  return Number(t);
}

function fromCLI(type, s) {
  switch (type) {
    case "i32": return showBits("i32", BigInt(s));
    case "i64": return showBits("i64", BigInt(s));
    case "f32": { const x = parseFloatText(s); return Number.isNaN(x) ? "f32:nan" : showBits("f32", f32Bits(x)); }
    case "f64": { const x = parseFloatText(s); return Number.isNaN(x) ? "f64:nan" : showBits("f64", f64Bits(x)); }
    case "v128": return showBits("v128", BigInt(s)); // the CLI prints v128 in decimal
    case "ref": return /null/i.test(s) ? "ref:null" : "ref:nonnull";
    default: throw new Error(`unknown result type ${type}`);
  }
}

function classifyError(stderr) {
  // Allocation failures (GC heap, huge array.new) are resource exhaustion.
  const alloc = stderr.match(/GC heap out of memory[^\n]*|allocation size too large|out of memory/);
  if (alloc) return { outcome: "exhausted", reason: alloc[0] };
  const trap = stderr.match(/wasm trap: (.*)/);
  if (trap) {
    if (/call stack exhausted/.test(trap[1])) return { outcome: "exhausted", reason: trap[1] };
    return { outcome: "trap", reason: trap[1] };
  }
  if (/exception/i.test(stderr) && /thrown|uncaught/i.test(stderr)) return { outcome: "exception", reason: "uncaught exception" };
  if (/failed to parse WebAssembly module|WebAssembly translation error|Invalid input WebAssembly/i.test(stderr)) {
    return { outcome: "invalid", reason: stderr.split("\n").slice(-3).join(" ").trim() };
  }
  if (/unknown import|incompatible import|import.*(not found|type)/i.test(stderr)) {
    return { outcome: "unlinkable", reason: stderr.split("\n").slice(-3).join(" ").trim() };
  }
  return { outcome: "error", reason: stderr.trim().split("\n").slice(-4).join(" ") };
}

try {
  const { path } = binaryOf(file);
  const sig = signatures(path);
  const preload = [];
  if (sig.importsSpectest) preload.push("--preload", `spectest=${binaryOf(join(HERE, "spectest.wat")).path}`);
  const ty = sig.exports[name];
  if (!ty) throw Object.assign(new Error(`no function export '${name}'`), { outcome: "error" });
  const args = rawArgs.map(parseArg);
  if (args.length !== ty.params.length || args.some((a, i) => a.type !== ty.params[i])) {
    throw Object.assign(new Error("argument count or types do not match the export"), { outcome: "error" });
  }
  const r = spawnSync(WASMTIME, ["run", ...FLAGS, ...preload, "--invoke", name, path, ...args.map(toCLI)],
    { encoding: "utf8" });
  if (r.error) throw r.error;
  if (r.status !== 0) {
    emit(classifyError(r.stderr));
  } else {
    const lines = r.stdout.split("\n").filter((l) => l.trim() !== "");
    if (lines.length !== ty.results.length) {
      emit({ outcome: "error", reason: `expected ${ty.results.length} results, got: ${r.stdout.trim()}` });
    } else {
      emit({ outcome: "values", values: lines.map((l, i) => fromCLI(ty.results[i], l.trim())) });
    }
  }
} catch (e) {
  emit({ outcome: e.outcome ?? "error", reason: String(e?.message ?? e) });
}
