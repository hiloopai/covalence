#!/usr/bin/env node
// Node (V8) runner with the same JSON output as run-lean.mjs.
//
// Usage: node tools/wasm-lean/run-node.mjs <file.wasm|file.wat> <export> [args...]
//        node tools/wasm-lean/run-node.mjs <file> --validate
// Arguments: i32:V i64:V f32:0xBITS f64:0xBITS ref:null (v128 cannot cross the
// JS boundary and is reported as unsupported). i64 values are passed as BigInt.
//        node tools/wasm-lean/run-node.mjs <file> --batch < calls.txt
//          (one `<export> [args...]` line per call, one result line each)
// The `spectest` module is provided as a JS import object (print* are no-ops).
import { readFileSync } from "node:fs";
import {
  binaryOf, emit, f32Bits, f32FromBits, f64Bits, f64FromBits, parseArg, showBits, signatures,
} from "./common.mjs";

const [file, name, ...rawArgs] = process.argv.slice(2);
if (!file || !name) {
  console.error("usage: run-node.mjs <file.wasm|file.wat> <export> [args...]");
  process.exit(64);
}

function spectest() {
  const nop = () => {};
  let table64;
  try {
    table64 = new WebAssembly.Table({ element: "anyfunc", initial: 10n, maximum: 20n, address: "i64" });
  } catch { table64 = undefined; }
  const imports = {
    print: nop, print_i32: nop, print_i64: nop, print_f32: nop, print_f64: nop,
    print_i32_f32: nop, print_f64_f64: nop,
    global_i32: new WebAssembly.Global({ value: "i32", mutable: false }, 666),
    global_i64: new WebAssembly.Global({ value: "i64", mutable: false }, 666n),
    global_f32: new WebAssembly.Global({ value: "f32", mutable: false }, f32FromBits(0x4426a666n)),
    global_f64: new WebAssembly.Global({ value: "f64", mutable: false }, f64FromBits(0x4084d4cccccccccdn)),
    memory: new WebAssembly.Memory({ initial: 1, maximum: 2 }),
    table: new WebAssembly.Table({ element: "anyfunc", initial: 10, maximum: 20 }),
  };
  if (table64) imports.table64 = table64;
  return imports;
}

function toJS(a) {
  if (a.type === "ref") return null;
  switch (a.type) {
    case "i32": return Number(BigInt.asIntN(32, a.bits));
    case "i64": return BigInt.asIntN(64, a.bits);
    case "f32": return f32FromBits(a.bits);
    case "f64": return f64FromBits(a.bits);
    default: throw Object.assign(new Error(`${a.type} arguments cannot cross the JS boundary`), { outcome: "unsupported" });
  }
}

function fromJS(type, v) {
  switch (type) {
    case "i32": return showBits("i32", BigInt(v >>> 0));
    case "i64": return showBits("i64", BigInt.asUintN(64, v));
    case "f32": return showBits("f32", f32Bits(v));
    case "f64": return showBits("f64", f64Bits(v));
    case "ref": return v === null ? "ref:null" : typeof v === "function" ? "ref:func" : "ref:nonnull";
    default: throw Object.assign(new Error(`${type} results cannot cross the JS boundary`), { outcome: "unsupported" });
  }
}

function classify(e) {
  if (e.outcome) return { outcome: e.outcome, reason: e.message };
  if (e instanceof WebAssembly.CompileError) return { outcome: "invalid", reason: e.message };
  if (e instanceof WebAssembly.LinkError) return { outcome: "unlinkable", reason: e.message };
  // Allocation failures are resource exhaustion, not traps (e.g. a huge array.new).
  if (/array is too large|out of memory|allocation (failed|size)/i.test(e?.message ?? "")) {
    return { outcome: "exhausted", reason: e.message };
  }
  if (e instanceof WebAssembly.RuntimeError) return { outcome: "trap", reason: e.message };
  if (typeof WebAssembly.Exception === "function" && e instanceof WebAssembly.Exception) {
    return { outcome: "exception", reason: "uncaught exception" };
  }
  // V8 refuses to call an export whose signature has v128 (JS API ToJSValue/ToWebAssemblyValue).
  if (e instanceof TypeError && /type incompatibility when transforming from\/to JS/.test(e.message)) {
    return { outcome: "unsupported", reason: e.message };
  }
  if (e instanceof RangeError && /call stack/i.test(e.message)) return { outcome: "exhausted", reason: e.message };
  return { outcome: "error", reason: String(e?.message ?? e) };
}

function runOne(bytes, sig, mod, name, rawArgs) {
  try {
    const inst = new WebAssembly.Instance(mod, sig.importsSpectest ? { spectest: spectest() } : {});
    const ty = sig.exports[name];
    const fn = inst.exports[name];
    if (!ty || typeof fn !== "function") throw Object.assign(new Error(`no function export '${name}'`), { outcome: "error" });
    const args = rawArgs.map(parseArg);
    if (args.length !== ty.params.length || args.some((a, i) => a.type !== ty.params[i])) {
      throw Object.assign(new Error("argument count or types do not match the export"), { outcome: "error" });
    }
    const r = fn(...args.map(toJS));
    const rs = ty.results.length === 1 ? [r] : ty.results.length === 0 ? [] : [...r];
    return { outcome: "values", values: rs.map((v, i) => fromJS(ty.results[i], v)) };
  } catch (e) {
    return classify(e);
  }
}

try {
  const { bytes, path } = binaryOf(file);
  if (name === "--validate") {
    emit({ outcome: WebAssembly.validate(bytes) ? "valid" : "invalid" });
    process.exit(0);
  }
  const sig = signatures(path);
  let mod;
  try { mod = new WebAssembly.Module(bytes); } catch (e) { mod = classify(e); }
  if (name === "--batch") {
    // One `<export> [args...]` line per call on stdin; each call on a fresh instance.
    const lines = readFileSync(0, "utf8").split("\n").map((l) => l.trim()).filter((l) => l);
    for (const l of lines) {
      const [n, ...as] = l.split(/\s+/);
      emit(mod instanceof WebAssembly.Module ? runOne(bytes, sig, mod, n, as) : mod);
    }
  } else {
    emit(mod instanceof WebAssembly.Module ? runOne(bytes, sig, mod, name, rawArgs) : mod);
  }
} catch (e) {
  emit(classify(e));
}
