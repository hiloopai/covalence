#!/usr/bin/env node
// Wasm 2.0 subset coverage over the official testsuite.
//
// There is no executable Wasm 2.0 interpreter and no decidable Wasm 2.0
// validator in this repository: the `Silmaril/Wasm/V2/**` layer is relational.
// What *is* computable is the syntactic retraction
//
//   Silmaril.Wasm.V2.Module.ofCore? : Wasm.Module -> Option V2.Module
//
// which recognises exactly the Wasm 2.0 image of the Core 3.0 source syntax,
// together with its two sections `V2.Module.toCore` (syntax-faithful) and
// `V2.Module.toCoreBinary` (decoder-faithful; see issue #651 and the module
// docstring of `Silmaril/Wasm/V2/ToCore/Modules.lean`).
//
// So this harness answers, per `.wast` file of the 2.0-relevant testsuite:
//   * how many modules the Core 3.0 decoder (`wasm-lean`) decodes;
//   * how many of those are inside the Wasm 2.0 fragment (`ofCore?` accepts);
//   * for the ones outside, *why* -- which Core 3.0 feature puts them out;
//   * and, for the ones inside, whether the round trip `ofCore? >> toCore`
//     (or `>> toCoreBinary`) gives the decoded module back. A module inside
//     the fragment whose round trip fails is a bug in `toCore`/`ofCore?`: it
//     is reported as `MISMATCH` and makes the run exit non-zero.
//
// Pipeline, per `.wast` file:
//   1. `wasm-tools json-from-wast` splits the script into commands and `.wasm`
//      files (the same step as `testsuite.mjs`);
//   2. every module of a command that is expected to *decode* is run through
//      `wasm-lean --ns M<k>`, giving one generated Lean file per `.wast`;
//   3. that file is run with `lean --run` (environment captured once from
//      `lake env`, so the per-file runs do not contend for the build lock) and
//      prints one JSON verdict line per module.
//
// Usage:
//   node tools/wasm-lean/v2-coverage.mjs <spec>/test/core
//        [--profile v2|all] [--only REGEX] [--jobs N] [--out DIR]
//        [--report FILE.md] [--timeout SECONDS] [--list]
//
// `--profile v2` (default) runs the 2.0 surface of the suite; `--profile all`
// adds every remaining file that is not part of a post-2.0 proposal. See the
// "Wasm 2.0 subset coverage" section of tools/wasm-lean/README.md.
import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { cpus } from "node:os";
import { ROOT, TOOLS_BIN, wasmLeanBin } from "./common.mjs";

// ------------------------------------------------------------------ options

const argv = process.argv.slice(2);
const opt = {
  suite: null,
  profile: "v2",
  only: null,
  jobs: Math.max(1, Math.min(8, cpus().length >> 2)),
  out: join(ROOT, ".lake", "wasm-lean-v2cov"),
  report: null,
  timeout: 1800,
  list: false,
};
for (let i = 0; i < argv.length; i++) {
  const a = argv[i];
  if (a === "--profile") opt.profile = argv[++i];
  else if (a === "--only") opt.only = new RegExp(argv[++i]);
  else if (a === "--jobs") opt.jobs = Math.max(1, Number(argv[++i]));
  else if (a === "--out") opt.out = argv[++i];
  else if (a === "--report") opt.report = argv[++i];
  else if (a === "--timeout") opt.timeout = Number(argv[++i]);
  else if (a === "--list") opt.list = true;
  else if (a.startsWith("-")) { console.error(`unknown option ${a}`); process.exit(64); }
  else opt.suite = a;
}
if (!opt.suite || !["v2", "all"].includes(opt.profile)) {
  console.error("usage: v2-coverage.mjs <spec>/test/core [--profile v2|all] [--only REGEX]" +
    " [--jobs N] [--out DIR] [--report FILE.md] [--timeout SECONDS] [--list]");
  process.exit(64);
}

// ------------------------------------------------------- the 2.0 test surface
//
// Chosen by feature, from the five proposals Wasm 2.0 absorbed (sign
// extension, non-trapping float-to-int, multi-value, reference types, bulk
// memory, fixed-width SIMD) plus the 1.0 surface those proposals changed.
// Paths are relative to `test/core`.

const V2_FILES = [
  // --- fixed-width SIMD (all of it is 2.0)
  ...["address", "align", "bit_shift", "bitwise", "boolean", "const", "conversions",
    "f32x4", "f32x4_arith", "f32x4_cmp", "f32x4_pmin_pmax", "f32x4_rounding",
    "f64x2", "f64x2_arith", "f64x2_cmp", "f64x2_pmin_pmax", "f64x2_rounding",
    "i16x8_arith", "i16x8_arith2", "i16x8_cmp", "i16x8_extadd_pairwise_i8x16",
    "i16x8_extmul_i8x16", "i16x8_q15mulr_sat_s", "i16x8_sat_arith",
    "i32x4_arith", "i32x4_arith2", "i32x4_cmp", "i32x4_dot_i16x8",
    "i32x4_extadd_pairwise_i16x8", "i32x4_extmul_i16x8",
    "i32x4_trunc_sat_f32x4", "i32x4_trunc_sat_f64x2",
    "i64x2_arith", "i64x2_arith2", "i64x2_cmp", "i64x2_extmul_i32x4",
    "i8x16_arith", "i8x16_arith2", "i8x16_cmp", "i8x16_sat_arith",
    "int_to_int_extend", "lane", "linking", "load", "load16_lane", "load32_lane",
    "load64_lane", "load8_lane", "load_extend", "load_splat", "load_zero",
    "memory-multi", "select", "splat", "store", "store16_lane", "store32_lane",
    "store64_lane", "store8_lane"].map((s) => `simd/simd_${s}.wast`),
  // --- bulk memory operations
  ...["bulk", "memory_copy", "memory_fill", "memory_init", "table-sub",
    "table_copy", "table_fill", "table_init"].map((s) => `bulk-memory/${s}.wast`),
  // --- reference types
  "elem.wast", "ref.wast", "ref_func.wast", "ref_is_null.wast", "ref_null.wast",
  "select.wast", "table.wast", "table_get.wast", "table_grow.wast",
  "table_set.wast", "table_size.wast", "linking.wast",
  // --- multi-value (the suite has no multi_value.wast: the proposal's tests
  //     were folded into the control-flow, type and call files)
  "block.wast", "br.wast", "br_if.wast", "br_table.wast", "call.wast",
  "call_indirect.wast", "func.wast", "if.wast", "loop.wast", "return.wast",
  "type.wast", "unreached-valid.wast",
  // --- sign extension and non-trapping float-to-int
  "conversions.wast", "i32.wast", "i64.wast",
  // --- the 1.0 surface the proposals above touch
  "data.wast", "memory.wast", "memory_grow.wast", "memory_redundancy.wast",
  "memory_size.wast", "memory_trap.wast", "f32.wast", "f32_bitwise.wast",
  "f32_cmp.wast", "f64.wast", "f64_bitwise.wast", "f64_cmp.wast",
  "global.wast", "start.wast", "binary.wast", "binary-leb128.wast",
];

/** Post-2.0 proposals: directories with no Wasm 2.0 reading. */
const POST_V2_DIRS = ["gc", "exceptions", "memory64", "multi-memory", "relaxed-simd"];
/** Post-2.0 proposals: single files. */
const POST_V2_FILES = [
  // typed function references
  "br_on_non_null.wast", "br_on_null.wast", "call_ref.wast", "local_init.wast",
  "ref_as_non_null.wast",
  // tail calls
  "return_call.wast", "return_call_indirect.wast", "return_call_ref.wast",
  // the GC type system (canonicalisation, recursive and sub types)
  "type-canon.wast", "type-equivalence.wast", "type-rec.wast",
  // 3.0 text/script surface rather than a module-level feature
  "annotations.wast", "instance.wast", "obsolete-keywords.wast",
];

/** Everything in `test/core` that is not a post-2.0 proposal. */
function allFiles(suite) {
  return readdirSync(suite, { recursive: true })
    .filter((f) => f.endsWith(".wast"))
    .map((f) => f.replaceAll("\\", "/"))
    .filter((f) => !POST_V2_DIRS.some((d) => f.startsWith(d + "/")))
    .filter((f) => !POST_V2_FILES.includes(f))
    .sort();
}

function selectFiles() {
  const base = opt.profile === "v2"
    ? V2_FILES.filter((f) => existsSync(join(opt.suite, f)))
    : allFiles(opt.suite);
  const sel = [...new Set(base)].sort();
  return opt.only ? sel.filter((f) => opt.only.test(f)) : sel;
}

// --------------------------------------------------------------- environment

const WASM_TOOLS = join(TOOLS_BIN, "wasm-tools");

/** The `lake env` environment, captured once. */
function leanEnv() {
  const lock = process.env.SILMARIL_LAKE_LOCK;
  const useFlock = lock && existsSync("/usr/bin/flock");
  const cmd = useFlock ? "/usr/bin/flock" : "lake";
  const args = useFlock ? [lock, "lake", "env", "printenv"] : ["env", "printenv"];
  const r = spawnSync(cmd, args, { cwd: ROOT, encoding: "utf8", maxBuffer: 1 << 26 });
  if (r.status !== 0) {
    console.error(`lake env printenv failed: ${(r.stderr ?? "").trim().split("\n")[0]}`);
    process.exit(70);
  }
  const env = { ...process.env };
  for (const line of r.stdout.split("\n")) {
    const k = line.indexOf("=");
    if (k > 0) env[line.slice(0, k)] = line.slice(k + 1);
  }
  return env;
}

// --------------------------------------------------- the generated Lean file
//
// For each decoded module `c : Silmaril.Wasm.Module` the generated file prints
//   {"ns":"M3","status":"exact"|"binary"|"MISMATCH"|"out","reasons":[...]}
// `exact`   : `ofCore?` accepts and `toCore` returns `c`;
// `binary`  : `ofCore?` accepts and `toCoreBinary` returns `c` -- the element
//             segment retyping of issue #651 (the Core 3.0 decoder gives
//             function-index element segments `(ref func)`, the 2.0 abstract
//             syntax says `funcref`);
// `elemtype`: `toCore m` and `c` agree after `Module.binaryRetype` is applied
//             to both, but neither section alone returns `c` -- the module
//             mixes the two legal encodings of a 2.0 element segment (an
//             `(elem funcref)` next to an `(elem func)`: same 2.0 abstract
//             segment, `Belem` kind 5 and kind 1, decoded to `funcref` and to
//             `(ref func)`). Still a correct round trip, see #651;
// `MISMATCH`: `ofCore?` accepts and none of the three holds -- a bug;
// `out`     : outside the 2.0 fragment, `reasons` says which features.
//
// `Silmaril.Wasm.Module` has no `DecidableEq` (`Data.bytes` is a `ByteArray`
// and `Instr` derives only `Repr`), so the round trip is compared on the
// derived `Repr` normal form.

const PRELUDE = `-- Generated by tools/wasm-lean/v2-coverage.mjs. Do not edit.
import Silmaril.Wasm.Conformance.Runner
import Silmaril.Wasm.V2.ToCore.Modules

set_option maxRecDepth 1000000
set_option maxHeartbeats 0

open Silmaril.Wasm

`;

const CHECKER = String.raw`
namespace Silmaril.Wasm.V2Coverage

open Silmaril.Wasm.V2

def stripPrefix (p s : String) : String :=
  if s.startsWith p then (s.drop p.length).toString else s

/-- The constructor name at the head of a Repr rendering. -/
def ctorName (s : String) : String :=
  let s := if s.startsWith "(" then (s.drop 1).toString else s
  let s := (s.takeWhile fun c => c.isAlphanum || c == '.' || c == '_').toString
  stripPrefix "Silmaril.Wasm." (stripPrefix "Silmaril.Wasm.Instr." s)

/-- The sub-expressions of a structured instruction. -/
def subInstrs : Silmaril.Wasm.Instr → List Silmaril.Wasm.Instr
  | .block _ b => b
  | .loop _ b => b
  | .if_ _ t e => t ++ e
  | .tryTable _ _ b => b
  | _ => []

/-- The block type of a structured instruction. -/
def blockTypeOf : Silmaril.Wasm.Instr → Option Silmaril.Wasm.BlockType
  | .block t _ | .loop t _ | .if_ t _ _ | .tryTable t _ _ => some t
  | _ => none

/-- A structured instruction whose body is fine is rejected for its block type. -/
def whyStructured (i : Silmaril.Wasm.Instr) : String :=
  match blockTypeOf i with
  | some t => if (BlockType.ofCore? t).isSome then "" else " (block type outside 2.0)"
  | none => ""

/-- The names of the instructions Instr.ofCore? rejects, descending into
structured instructions so that the name is the offending leaf. -/
partial def badInstrs (is : List Silmaril.Wasm.Instr) : List String :=
  is.flatMap fun i =>
    if (Instr.ofCore? i).isSome then [] else
      match badInstrs (subInstrs i) with
      | [] => [ctorName (reprStr i) ++ whyStructured i]
      | r => r

def inExpr (what : String) (e : Silmaril.Wasm.Expr) : List String :=
  (badInstrs e).map fun n => what ++ ": " ++ n

/-- Why a Core 3.0 module is outside the Wasm 2.0 fragment. -/
def diagnose (c : Silmaril.Wasm.Module) : List String :=
  (if c.tags.isEmpty then [] else ["tag section (exception handling)"]) ++
  (c.types.filterMap fun t =>
    if (FuncType.ofCoreRec? t).isSome then none
    else some "type: not a singleton final func rec group (GC / subtyping)") ++
  (c.imports.filterMap fun i =>
    if (Import.ofCore? i).isSome then none
    else some ("import: extern type outside 2.0: " ++ ctorName (reprStr i.type))) ++
  (c.globals.flatMap fun g =>
    if (Global.ofCore? g).isSome then [] else
      (if (GlobalType.ofCore? g.type).isSome then []
       else ["global: value type outside 2.0 (typed / GC reference)"]) ++
      inExpr "global init" g.init) ++
  (c.memories.flatMap fun m =>
    if (MemoryType.ofCore? m).isSome then [] else
      (if m.address == Silmaril.Wasm.AddrType.i32 then [] else ["memory: memory64 address type"]) ++
      (if (Limits.ofCore? m.limits).isSome then [] else ["memory: limits above 2^32"])) ++
  (c.tables.flatMap fun t =>
    if (TableType.ofCoreTable? t).isSome then [] else
      if (TableType.ofCore? t.type).isSome then
        ["table: initializer is not the implicit null of the element type"]
      else
        (if t.type.address == Silmaril.Wasm.AddrType.i32 then [] else ["table: table64 address type"]) ++
        (if (Limits.ofCore? t.type.limits).isSome then [] else ["table: limits above 2^32"]) ++
        (if (RefType.ofCore? t.type.element).isSome then []
         else ["table: element type outside 2.0 (typed / GC reference)"])) ++
  (c.funcs.flatMap fun f =>
    if (Func.ofCore? f).isSome then [] else
      (f.locals.filterMap fun t =>
        if (ValType.ofCore? t).isSome then none
        else some "func local: value type outside 2.0 (typed / GC reference)") ++
      inExpr "func body" f.body) ++
  (c.elems.flatMap fun e =>
    if (Elem.ofCore? e).isSome then [] else
      (if (RefType.ofCoreElem? e.type).isSome then []
       else ["elem: element type outside 2.0 (typed / GC reference)"]) ++
      e.init.flatMap (inExpr "elem init") ++
      (match e.mode with
       | .active _ o => inExpr "elem offset" o
       | _ => [])) ++
  (c.data.flatMap fun d =>
    if (Data.ofCore? d).isSome then [] else
      (match d.mode with
       | .active _ o => inExpr "data offset" o
       | _ => [])) ++
  (c.exports.filterMap fun e =>
    if (Export.ofCore? e).isSome then none else some "export: tag export")

def escape (s : String) : String :=
  s.foldl (fun acc ch =>
    if ch == '"' then acc ++ "\\\""
    else if ch == '\\' then acc ++ "\\\\"
    else if ch.toNat < 32 || ch.toNat > 126 then acc ++ "?"
    else acc.push ch) ""

def jsonList (xs : List String) : String :=
  "[" ++ String.intercalate "," (xs.map fun s => "\"" ++ escape s ++ "\"") ++ "]"

/-- The length of the longest common prefix of two strings. -/
def commonPrefix (a b : String) : Nat :=
  ((a.toList.zip b.toList).takeWhile fun p => p.1 == p.2).length

def window (s : String) (n : Nat) : String := ((s.drop n).take 70).toString

/-- The verdict for one decoded module. -/
def report (ns : String) (c : Silmaril.Wasm.Module) : String :=
  let target := reprStr c
  let (status, reasons) :=
    match Module.ofCore? c with
    | none =>
        let r := diagnose c
        ("out", if r.isEmpty then ["unknown: ofCore? rejected but no component did"] else r)
    | some m =>
        if (Module.toCore m).map reprStr == some target then ("exact", [])
        else if (Module.toCoreBinary m).map reprStr == some target then ("binary", [])
        else if (Module.toCore m).map (fun x => reprStr (Module.binaryRetype x))
                  == some (reprStr (Module.binaryRetype c)) then ("elemtype", [])
        else
          match Module.toCore m with
          | none => ("MISMATCH", ["toCore = none"])
          | some c' =>
              let got := reprStr c'
              let n := commonPrefix got target
              ("MISMATCH",
                ["differs at character " ++ toString n,
                 "toCore: " ++ window got n,
                 "decoded: " ++ window target n])
  "{\"ns\":\"" ++ escape ns ++ "\",\"status\":\"" ++ status ++ "\",\"reasons\":"
    ++ jsonList reasons ++ "}"

end Silmaril.Wasm.V2Coverage
`;

function generate(frags, names) {
  const entries = names.map((n) => `(${JSON.stringify(n)}, ${n}.testModule)`).join(",\n  ");
  return PRELUDE + frags.join("\n") + CHECKER + `
def v2CoverageModules : List (String × Silmaril.Wasm.Module) := [
  ${entries}
]

def main : IO Unit := do
  for (n, c) in v2CoverageModules do
    IO.println (Silmaril.Wasm.V2Coverage.report n c)
`;
}

// ------------------------------------------------------------ one .wast file

/** Blank out (keeping line numbers) the top-level form of a `.wast` text that
 * contains line `line`; returns the patched text, its start line and head
 * keyword. Used when `wasm-tools json-from-wast` cannot parse a form. */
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

// Commands whose module is a *well-formed* binary the decoder is expected to
// accept. `assert_invalid` and `assert_malformed` are deliberately left out:
// their modules are not valid Wasm, so "is it inside the 2.0 fragment" is not
// a meaningful question about them.
const MODULE_COMMANDS = new Set([
  "module", "module_definition", "assert_unlinkable", "assert_uninstantiable", "assert_trap",
]);

/** Split one `.wast`, decode its modules, write the generated Lean file. */
function prepare(wast, dir) {
  mkdirSync(dir, { recursive: true });
  let text = readFileSync(wast, "utf8");
  let src = wast;
  const skipped = [];
  for (let tries = 0; ; tries++) {
    const j = spawnSync(WASM_TOOLS,
      ["json-from-wast", src, "-o", join(dir, "script.json"), "--wasm-dir", dir],
      { encoding: "utf8" });
    if (j.status === 0) break;
    const m = j.stderr.match(/--> .*:(\d+):\d+/);
    const cut = m && tries < 20 ? blankForm(text, Number(m[1])) : null;
    if (!cut) return { error: `json-from-wast: ${j.stderr.trim().split("\n")[0]}` };
    text = cut.text;
    skipped.push(`line ${cut.line} (${cut.head}): ${j.stderr.trim().split("\n")[0]}`);
    src = join(dir, "patched.wast");
    writeFileSync(src, text);
  }
  const script = JSON.parse(readFileSync(join(dir, "script.json"), "utf8"));

  const frags = [], names = [], lines = [], undecoded = [];
  const seen = new Set();
  const bin = wasmLeanBin();
  for (const c of script.commands) {
    const fname = c.filename ?? c.module?.filename;
    if (!MODULE_COMMANDS.has(c.type) || !fname?.endsWith(".wasm") || seen.has(fname)) continue;
    seen.add(fname);
    const ns = `M${names.length}`;
    const r = spawnSync(bin, ["--ns", ns, join(dir, fname)], { encoding: "utf8", maxBuffer: 1 << 30 });
    if (r.status === 0) { frags.push(r.stdout); names.push(ns); lines.push(c.line); continue; }
    const msg = (r.stderr ?? "").trim();
    undecoded.push({
      line: c.line,
      kind: msg.startsWith("UNSUPPORTED:") ? "unsupported" : msg.startsWith("MALFORMED:") ? "malformed" : "error",
      msg: msg.replace(/^(UNSUPPORTED|MALFORMED): /, "")
        .replace(/ *\(?at offset 0x[0-9a-f]+\)?/, "").slice(0, 120),
    });
  }
  writeFileSync(join(dir, "Gen.lean"), generate(frags, names));
  return { names, lines, undecoded, skipped };
}

function runLean(dir, env) {
  return new Promise((res) => {
    const p = spawn("lean", ["--run", join(dir, "Gen.lean")], { cwd: ROOT, env });
    const lines = [];
    let buf = "", err = "";
    p.stdout.on("data", (d) => {
      buf += d;
      let k;
      while ((k = buf.indexOf("\n")) >= 0) { lines.push(buf.slice(0, k)); buf = buf.slice(k + 1); }
    });
    p.stderr.on("data", (d) => { if (err.length < 1 << 16) err += d; });
    const timer = setTimeout(() => p.kill("SIGKILL"), opt.timeout * 1000);
    p.on("error", (e) => { clearTimeout(timer); res({ code: -1, lines, err: String(e) }); });
    p.on("close", (code, sig) => {
      clearTimeout(timer);
      if (buf) lines.push(buf);
      res({ code, sig, lines, err });
    });
  });
}

async function runFile(rel, env) {
  const t0 = Date.now();
  const dir = join(opt.out, rel.replace(/\//g, "__").replace(/\.wast$/, ""));
  const prep = prepare(join(opt.suite, rel), dir);
  if (prep.error) return { file: rel, error: prep.error, ms: Date.now() - t0 };
  const out = {
    file: rel, decoded: prep.names.length, undecoded: prep.undecoded,
    skipped: prep.skipped, exact: 0, binary: 0, elemtype: 0, mismatch: [], outside: [],
  };
  if (prep.names.length === 0) { out.ms = Date.now() - t0; return out; }
  const r = await runLean(dir, env);
  const got = [];
  for (const line of r.lines) {
    if (!line.startsWith("{")) continue;
    try { got.push(JSON.parse(line)); } catch { /* not a verdict line */ }
  }
  if (got.length !== prep.names.length) {
    out.error = `lean --run: ${got.length}/${prep.names.length} verdicts` +
      (r.sig ? ` (killed by ${r.sig})` : ` (exit ${r.code})`) +
      (r.err ? `: ${r.err.trim().split("\n").slice(0, 4).join(" | ").slice(0, 600)}` : "");
  }
  for (const g of got) {
    const at = prep.lines[prep.names.indexOf(g.ns)];
    const rec = { ...g, line: at };
    if (g.status === "exact") out.exact++;
    else if (g.status === "binary") out.binary++;
    else if (g.status === "elemtype") out.elemtype++;
    else if (g.status === "MISMATCH") out.mismatch.push(rec);
    else out.outside.push(rec);
  }
  out.ms = Date.now() - t0;
  return out;
}

// --------------------------------------------------------------------- main

const files = selectFiles();
if (opt.list) { for (const f of files) console.log(f); process.exit(0); }
if (!existsSync(WASM_TOOLS)) {
  console.error(`wasm-tools not found at ${WASM_TOOLS} (set $WASM_TOOLS_BIN)`);
  process.exit(69);
}
mkdirSync(opt.out, { recursive: true });
wasmLeanBin();
const env = leanEnv();

const results = new Array(files.length);
let next = 0, done = 0;
async function worker() {
  for (;;) {
    const i = next++;
    if (i >= files.length) return;
    const r = results[i] = await runFile(files[i], env);
    done++;
    const tag = r.decoded === undefined ? `ERROR ${r.error}`
      : `${r.decoded} decoded, ${inV2(r)} in 2.0` +
        (r.mismatch.length ? `, ${r.mismatch.length} MISMATCH` : "") +
        (r.error ? `, ERROR ${r.error}` : "");
    console.error(`[${done}/${files.length}] ${r.file}: ${tag} (${(r.ms / 1000).toFixed(1)}s)`);
  }
}
await Promise.all(Array.from({ length: Math.min(opt.jobs, files.length) }, worker));

// ------------------------------------------------------------------ summary

const total = {
  files: results.length,
  decoded: 0, undecoded: 0, exact: 0, binary: 0, elemtype: 0, mismatch: 0, outside: 0, errors: 0,
};
const reasons = new Map(), undecodedReasons = new Map();
for (const r of results) {
  if (r.error) total.errors++;
  total.decoded += r.decoded ?? 0;
  total.undecoded += r.undecoded?.length ?? 0;
  total.exact += r.exact ?? 0;
  total.binary += r.binary ?? 0;
  total.elemtype += r.elemtype ?? 0;
  total.mismatch += r.mismatch?.length ?? 0;
  total.outside += r.outside?.length ?? 0;
  for (const u of r.undecoded ?? []) {
    const k = `${u.kind}: ${u.msg}`;
    undecodedReasons.set(k, (undecodedReasons.get(k) ?? 0) + 1);
  }
  for (const o of r.outside ?? []) {
    for (const why of new Set(o.reasons)) reasons.set(why, (reasons.get(why) ?? 0) + 1);
  }
}
writeFileSync(join(opt.out, "results.json"),
  JSON.stringify({ opt: { ...opt, only: String(opt.only) }, total, results }));

const pct = (n, d) => (d ? ((100 * n) / d).toFixed(1) : "0.0") + "%";
/** Modules inside the 2.0 fragment: all three round-trip verdicts count. */
function inV2(r) { return r.exact + r.binary + r.elemtype; }
console.log(`files ${total.files}, modules decoded ${total.decoded} (${total.undecoded} not decoded)`);
console.log(`inside the 2.0 fragment: ${inV2(total)} ` +
  `(${pct(inV2(total), total.decoded)}) -- ${total.exact} exact round trip, ` +
  `${total.binary} via toCoreBinary, ${total.elemtype} up to the #651 element retyping`);
console.log(`outside the 2.0 fragment: ${total.outside}`);
console.log(`ROUND-TRIP MISMATCHES: ${total.mismatch}`);
if (total.errors) console.log(`harness errors: ${total.errors}`);

if (opt.report) writeFileSync(opt.report, markdown());
process.exit(total.mismatch > 0 || total.errors > 0 ? 1 : 0);

function markdown() {
  const L = [];
  L.push("# Wasm 2.0 subset coverage of the official testsuite", "");
  L.push(`Generated by \`tools/wasm-lean/v2-coverage.mjs --profile ${opt.profile}\` on ` +
    `${new Date().toISOString().slice(0, 10)}, suite \`${opt.suite}\`.`, "");
  L.push("Per decoded module: does `Silmaril.Wasm.V2.Module.ofCore?` accept it (is it inside the",
    "Wasm 2.0 fragment of the Core 3.0 source syntax), and does the round trip",
    "`ofCore? >> toCore` -- or `>> toCoreBinary`, the decoder-faithful section of issue #651 --",
    "return the decoded module?", "");
  L.push("| | modules |", "| --- | ---: |");
  L.push(`| decoded by \`wasm-lean\` | ${total.decoded} |`);
  L.push(`| inside the 2.0 fragment | ${inV2(total)} (${pct(inV2(total), total.decoded)}) |`);
  L.push(`| &nbsp;&nbsp;round trip exact (\`toCore\`) | ${total.exact} |`);
  L.push(`| &nbsp;&nbsp;round trip via \`toCoreBinary\` | ${total.binary} |`);
  L.push(`| &nbsp;&nbsp;round trip up to the #651 element retyping | ${total.elemtype} |`);
  L.push(`| **round-trip MISMATCH (bug)** | **${total.mismatch}** |`);
  L.push(`| outside the 2.0 fragment | ${total.outside} |`);
  L.push(`| not decoded (post-3.0 syntax / malformed) | ${total.undecoded} |`, "");

  if (total.mismatch) {
    L.push("## Round-trip mismatches -- BUGS", "");
    for (const r of results) {
      for (const m of r.mismatch ?? []) {
        L.push(`* \`${r.file}\` line ${m.line} (\`${m.ns}\`):`);
        for (const x of m.reasons) L.push(`  * ${x}`);
      }
    }
    L.push("");
  } else {
    L.push("**No round-trip mismatch.** Every module inside the fragment is returned by `toCore`,",
      "by `toCoreBinary`, or by `toCore` up to `Module.binaryRetype` on both sides. The last case",
      "is a module that mixes the two legal binary encodings of one 2.0 element segment -- an",
      "`(elem funcref)` next to an `(elem func)` is the same 2.0 segment `ELEM FUNCREF [] PASSIVE`",
      "written as `Belem` kind 5 and kind 1, which Core 3.0 decodes to `funcref` and to `(ref func)`",
      "respectively (issue #651). No single section can hit both, and `Module.binaryRetype` is",
      "exactly the normalisation that identifies them.", "");
  }

  L.push("## Why modules fall outside the 2.0 fragment", "");
  L.push("A module is counted once per distinct reason.", "");
  L.push("| reason | modules |", "| --- | ---: |");
  for (const [k, n] of [...reasons].sort((a, b) => b[1] - a[1])) L.push(`| ${k} | ${n} |`);
  L.push("");
  if (undecodedReasons.size) {
    L.push("## Modules the Core 3.0 decoder did not decode", "");
    L.push("| reason | modules |", "| --- | ---: |");
    for (const [k, n] of [...undecodedReasons].sort((a, b) => b[1] - a[1])) L.push(`| ${k} | ${n} |`);
    L.push("");
  }

  L.push("## Per file", "");
  L.push("| file | decoded | in 2.0 | outside | undecoded | mismatch |",
    "| --- | ---: | ---: | ---: | ---: | ---: |");
  for (const r of results) {
    if (r.decoded === undefined) { L.push(`| \`${r.file}\` | — | — | — | — | ERROR |`); continue; }
    L.push(`| \`${r.file}\` | ${r.decoded} | ${inV2(r)} | ${r.outside.length} |` +
      ` ${r.undecoded.length} | ${r.mismatch.length || ""} |`);
  }
  L.push("");
  const errs = results.filter((r) => r.error);
  if (errs.length) {
    L.push("## Harness errors", "");
    for (const r of errs) L.push(`* \`${r.file}\`: ${r.error}`);
    L.push("");
  }
  const skipped = results.filter((r) => r.skipped?.length);
  if (skipped.length) {
    L.push("## Forms `wasm-tools json-from-wast` could not parse (blanked out)", "");
    for (const r of skipped) for (const s of r.skipped) L.push(`* \`${r.file}\` ${s}`);
    L.push("");
  }
  L.push("## Files run", "");
  L.push("```", ...files, "```", "");
  return L.join("\n");
}
