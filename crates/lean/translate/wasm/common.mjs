// Shared helpers for the conformance runners (run-lean.mjs, run-node.mjs,
// run-wasmtime.mjs, smoke.mjs). All runners print one JSON line:
//   {"outcome":"values","values":["i32:0x0000002a", ...]}
// or {"outcome":"trap"|"exception"|"exhausted"|"invalid"|"unlinkable"|
//     "malformed"|"unsupported"|"error", "reason": "..."}.
// Values are fixed-width hexadecimal bit patterns (`i32:0x...`, `i64:0x...`,
// `f32:0x...`, `f64:0x...`, `v128:0x...`); references are `ref:null` or a
// runner-specific non-null form (`ref:func`, `ref:struct`, ...; engines that
// cannot tell print `ref:nonnull`).
import { execFileSync, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, renameSync } from "node:fs";
import { createHash } from "node:crypto";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

export const HERE = dirname(fileURLToPath(import.meta.url));
export const ROOT = resolve(process.env.SILMARIL_ROOT ?? process.cwd());
const COVALENCE_ROOT = resolve(HERE, "../../../..");
export const TOOLS_BIN = process.env.WASM_TOOLS_BIN ?? "";

export function wasmLeanBin() {
  const bin = process.env.WASM_LEAN ?? join(process.env.CARGO_TARGET_DIR ?? join(COVALENCE_ROOT, "target"), "release", "wasm-lean");
  if (!existsSync(bin)) {
    execFileSync("cargo", ["build", "--release", "-q", "--manifest-path", join(HERE, "Cargo.toml")],
      { stdio: "inherit" });
  }
  return bin;
}

export function cacheDir() {
  const d = process.env.WASM_LEAN_CACHE ?? join(ROOT, ".lake", "wasm-lean-cache");
  mkdirSync(d, { recursive: true });
  return d;
}

export function emit(obj) {
  process.stdout.write(JSON.stringify(obj) + "\n");
}

/** The binary for a `.wasm` or `.wat` input (text is converted with wasm-lean). */
export function binaryOf(file) {
  const bytes = readFileSync(file);
  if (bytes.subarray(0, 4).equals(Buffer.from([0, 0x61, 0x73, 0x6d]))) return { bytes, path: file };
  const out = join(cacheDir(), "W" + createHash("sha256").update(bytes).digest("hex").slice(0, 16) + ".wasm");
  if (!existsSync(out)) {
    const tmp = `${out}.${process.pid}.tmp`;
    const r = spawnSync(wasmLeanBin(), ["wat2wasm", file, "-o", tmp], { encoding: "utf8" });
    if (r.status !== 0) throw Object.assign(new Error(r.stderr.trim()), { outcome: "malformed" });
    renameSync(tmp, out);
  }
  return { bytes: readFileSync(out), path: out };
}

/** Parameter and result types of the function exports (`wasm-lean exports`). */
export function signatures(file) {
  const r = spawnSync(wasmLeanBin(), ["exports", file], { encoding: "utf8" });
  if (r.status !== 0) {
    const msg = r.stderr.trim();
    throw Object.assign(new Error(msg), { outcome: msg.startsWith("UNSUPPORTED") ? "unsupported" : "malformed" });
  }
  return JSON.parse(r.stdout);
}

const WIDTH = { i32: 32, i64: 64, f32: 32, f64: 64, v128: 128 };

/** Parse `type:value` into `{type, bits: BigInt}` (or `{type: "ref", null: true}`). */
export function parseArg(s) {
  const i = s.indexOf(":");
  const type = s.slice(0, i), v = s.slice(i + 1);
  if (type === "ref" && v === "null") return { type: "ref", null: true };
  const w = WIDTH[type];
  if (!w || i < 0) throw new Error(`cannot parse argument '${s}'`);
  const n = BigInt(v);
  if (n < -(1n << BigInt(w - 1)) || n >= 1n << BigInt(w)) throw new Error(`argument out of range '${s}'`);
  return { type, bits: BigInt.asUintN(w, n) };
}

export function hex(bits, w) {
  return "0x" + bits.toString(16).padStart(w / 4, "0");
}

export function showBits(type, bits) {
  return `${type}:${hex(BigInt.asUintN(WIDTH[type], bits), WIDTH[type])}`;
}

const dv = new DataView(new ArrayBuffer(8));
export function f32FromBits(b) { dv.setUint32(0, Number(b)); return dv.getFloat32(0); }
export function f64FromBits(b) { dv.setBigUint64(0, b); return dv.getFloat64(0); }
export function f32Bits(x) { dv.setFloat32(0, x); return BigInt(dv.getUint32(0)); }
export function f64Bits(x) { dv.setFloat64(0, x); return dv.getBigUint64(0); }

/** Canonical comparison form: NaNs of a type are all equal, non-null references
 * are all equal (engines differ in how much they reveal). */
export function normalize(v) {
  const [type, rest] = [v.slice(0, v.indexOf(":")), v.slice(v.indexOf(":") + 1)];
  if ((type === "f32" || type === "f64") && rest === "nan") return v;
  if (type === "f32" || type === "f64") {
    const b = BigInt(rest);
    const isNaN = type === "f32"
      ? (b & 0x7f800000n) === 0x7f800000n && (b & 0x7fffffn) !== 0n
      : (b & 0x7ff0000000000000n) === 0x7ff0000000000000n && (b & 0xfffffffffffffn) !== 0n;
    if (isNaN) return `${type}:nan`;
  }
  if (type === "ref" && rest !== "null") return "ref:nonnull";
  return v;
}

export function normalizeResult(r) {
  if (r.outcome !== "values") return r.outcome;
  return "values " + JSON.stringify(r.values.map(normalize));
}
