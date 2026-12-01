// Shared driver for the JS shell runners (run-jsc.mjs, run-spidermonkey.mjs):
// builds a call plan, runs shell-harness.js in the engine's shell, and prints
// the harness's JSON lines (the run-node.mjs format).
//
// Engines (both opt-in; see README "Browser engines"):
//   jsc           JavaScriptCore (Safari): the shell that ships with macOS,
//                 $JSC overrides the path.
//   spidermonkey  SpiderMonkey (Firefox): Mozilla's jsshell, installed by
//                 setup-browsers.sh; $SPIDERMONKEY overrides the path, else
//                 $JSSHELL_DIR/js.
//
// A module the engine rejects is reported `unsupported` (not `invalid`) when it
// needs a Wasm 3.0 feature the engine's feature probe (features.mjs) found
// missing, so that a missing feature never shows up as a discrepancy.
import { spawnSync } from "node:child_process";
import { existsSync, readFileSync, writeFileSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { HERE, binaryOf, emit, parseArg, signatures } from "./common.mjs";

export const JSSHELL_DIR = process.env.JSSHELL_DIR ?? join(process.env.HOME ?? ".", ".cache", "covalence", "lean", "jsshell");

export const ENGINES = {
  jsc: {
    label: "JavaScriptCore (Safari)",
    bin: () => process.env.JSC ?? "/System/Library/Frameworks/JavaScriptCore.framework/Versions/A/Helpers/jsc",
    // Off by default in the macOS 26.5 JSC: memory64 (implemented in the IPInt
    // tier only) and relaxed SIMD. Relaxed SIMD is incompatible with the IPInt
    // SIMD interpreter ("INCOHERENT OPTIONS": the shell aborts), so it stays
    // off unless JSC_RELAXED_SIMD=1, which also sets --useWasmIPIntSIMD=false
    // (SIMD code then skips the interpreter tier).
    flags: ["--useWasmMemory64=true",
      ...(process.env.JSC_RELAXED_SIMD === "1" ? ["--useWasmIPIntSIMD=false", "--useWasmRelaxedSIMD=true"] : [])],
    // jsc stops option parsing at the script; `--` separates script arguments.
    argv: (harness, plan) => [harness, "--", plan],
    install: "ships with macOS (JavaScriptCore.framework/Versions/A/Helpers/jsc)",
  },
  spidermonkey: {
    label: "SpiderMonkey (Firefox)",
    bin: () => process.env.SPIDERMONKEY ?? join(JSSHELL_DIR, "js"),
    // SpiderMonkey 157: GC, exnref, memory64, multi-memory and tail calls are
    // shipped (no pref left); relaxed SIMD is a pref that defaults to on, set
    // explicitly here. The old --wasm-<feature> flags now abort the shell
    // ("Wasm shell flags are now using prefs").
    flags: ["-P", "wasm_relaxed_simd=true"],
    argv: (harness, plan) => [harness, plan],
    install: "run tools/wasm-lean/setup-browsers.sh",
  },
};

export function engineAvailable(engine) {
  return existsSync(ENGINES[engine].bin());
}

/** Run a plan in the engine's shell; returns one result object per call (or
 * one `valid`/`invalid` object for a validate plan). */
export function runPlan(engine, plan, { timeout } = {}) {
  const e = ENGINES[engine];
  const n = plan.validate ? 1 : plan.calls.length;
  if (!engineAvailable(engine)) {
    return Array.from({ length: n }, () => ({ outcome: "error", reason: `${engine} shell not found at ${e.bin()} (${e.install})` }));
  }
  const dir = mkdtempSync(join(tmpdir(), `wasm-${engine}-`));
  try {
    const pf = join(dir, "plan.json");
    writeFileSync(pf, JSON.stringify(plan));
    const r = spawnSync(e.bin(), [...e.flags, ...e.argv(join(HERE, "shell-harness.js"), pf)],
      { encoding: "utf8", maxBuffer: 1 << 28, timeout: timeout ? timeout * 1000 : undefined });
    const out = (r.stdout ?? "").split("\n").filter((l) => l.startsWith("{")).map((l) => {
      try { return JSON.parse(l); } catch { return { outcome: "error", reason: l }; }
    });
    if (out.length < n) {
      // The shell died part way (crash, timeout, OOM kill): the calls it
      // finished keep their results, the next one carries the cause.
      // A signal is an engine crash: JSC's release assertions end the process
      // with SIGKILL (a PAC_EXCEPTION/EXC_BREAKPOINT crash report under
      // ~/Library/Logs/DiagnosticReports). An outside OOM kill looks the same,
      // so fuzz-diff.mjs logs `crash` as its own verdict, not as a discrepancy.
      const why = r.error?.code === "ETIMEDOUT" ? { outcome: "timeout" }
        : r.signal ? { outcome: "crash", reason: `${engine} died with ${r.signal} (engine crash, or killed for memory)` }
        : { outcome: "error", reason: `${engine} exited ${r.status ?? r.signal}: ${(r.stderr ?? "").trim().slice(-500)}` };
      while (out.length < n) out.push(why);
    }
    return out;
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

/** Build the calls of a plan from `<export> [args...]` lines. */
export function planCalls(sig, lines) {
  return lines.map(([name, ...raw]) => {
    const ty = sig.exports[name];
    if (!ty) return { name, params: [], results: [], args: [], error: `no function export '${name}'` };
    const args = raw.map(parseArg);
    const bad = args.length !== ty.params.length || args.some((a, i) => a.type !== ty.params[i]);
    return {
      name, params: ty.params, results: ty.results,
      args: args.map((a) => (a.null ? "ref:null" : `${a.type}:0x${a.bits.toString(16)}`)),
      ...(bad ? { error: "argument count or types do not match the export" } : {}),
    };
  });
}

/** CLI shared by run-jsc.mjs and run-spidermonkey.mjs:
 *    <file> <export> [args...] | <file> --validate | <file> --batch < calls.txt
 *  `--no-gate` turns off the feature gate (used by the feature probe itself). */
export async function main(engine) {
  let argv = process.argv.slice(2);
  const gate = !argv.includes("--no-gate");
  argv = argv.filter((a) => a !== "--no-gate");
  const [file, name, ...rawArgs] = argv;
  if (!file || !name) {
    console.error(`usage: run-${engine}.mjs <file.wasm|file.wat> <export> [args...] | --validate | --batch < calls.txt`);
    process.exit(64);
  }
  try {
    const { path } = binaryOf(file);
    if (name === "--validate") {
      emit(runPlan(engine, { wasm: path, validate: true })[0]);
      return;
    }
    const sig = signatures(path);
    const lines = name === "--batch"
      ? readFileSync(0, "utf8").split("\n").map((l) => l.trim()).filter((l) => l).map((l) => l.split(/\s+/))
      : [[name, ...rawArgs]];
    const calls = planCalls(sig, lines);
    const good = calls.filter((c) => !c.error);
    const res = good.length ? runPlan(engine, { wasm: path, spectest: !!sig.importsSpectest, calls: good }) : [];
    if (gate && res.length && res.every((r) => r.outcome === "invalid")) {
      const { missingFeatures } = await import("./features.mjs");
      const miss = missingFeatures(engine, path);
      if (miss.length) {
        const u = { outcome: "unsupported", reason: `needs ${miss.join(", ")} (missing in ${engine}): ${res[0].reason}` };
        res.fill(u);
      }
    }
    let k = 0;
    for (const c of calls) emit(c.error ? { outcome: "error", reason: c.error } : res[k++]);
  } catch (e) {
    emit({ outcome: e.outcome ?? "error", reason: String(e?.message ?? e) });
  }
}
