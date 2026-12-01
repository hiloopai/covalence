#!/usr/bin/env node
// Lean runner: decode with wasm-lean, then run Silmaril's Core 3.0 pipeline
// (validate? -> spectest linking -> instantiateInit? -> start -> invoke -> runI)
// through `lake env lean --run` on the generated file.
//
// Usage: node tools/wasm-lean/run-lean.mjs <file.wasm|file.wat>
//          [--fuel N] [--max-mem-pages N] [--max-table-elems N] <export> [args...]
//        node tools/wasm-lean/run-lean.mjs <file> --validate
//        node tools/wasm-lean/run-lean.mjs <file> [opts] --batch < calls.txt
//          (one `<export> [args...]` line per call on stdin, one result line each;
//           the module is elaborated once for the whole batch)
// Generated Lean files are cached under .lake/wasm-lean-cache (by content hash).
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, readFileSync, renameSync } from "node:fs";
import { join } from "node:path";
import { ROOT, cacheDir, emit, wasmLeanBin } from "./common.mjs";

const [file, ...rest] = process.argv.slice(2);
if (!file || rest.length === 0) {
  console.error("usage: run-lean.mjs <file.wasm|file.wat> [--fuel N] [--max-mem-pages N] [--max-table-elems N] <export> [args...]");
  process.exit(64);
}
const bytes = readFileSync(file);
const gen = join(cacheDir(), "M" + createHash("sha256").update(bytes).digest("hex").slice(0, 16) + ".lean");
if (!existsSync(gen)) {
  const tmp = `${gen}.${process.pid}.tmp`;
  const r = spawnSync(wasmLeanBin(), ["--main", file, "-o", tmp], { encoding: "utf8" });
  if (r.status !== 0) {
    const msg = r.stderr.trim();
    if (msg.startsWith("UNSUPPORTED:")) emit({ outcome: "unsupported", reason: msg.slice(12).trim() });
    else if (msg.startsWith("MALFORMED:")) emit({ outcome: "malformed", reason: msg.slice(10).trim() });
    else emit({ outcome: "error", reason: msg });
    process.exit(0);
  }
  renameSync(tmp, gen);
}
const lake = process.env.LAKE ?? "lake";
const isBatch = rest.includes("--batch");
// In batch mode Lean writes (and flushes) each result line straight to our stdout,
// so a caller that kills a long batch keeps the results already produced.
const r = spawnSync(lake, ["env", "lean", "--run", gen, ...rest], {
  cwd: ROOT, encoding: "utf8", maxBuffer: 1 << 28,
  ...(isBatch ? { input: readFileSync(0), stdio: ["pipe", "inherit", "pipe"] } : {}),
});
const outs = (r.stdout ?? "").trim().split("\n").filter((l) => l.startsWith("{"));
if (r.status === 0 && isBatch) {
  // already written
} else if (r.status === 0 && outs.length) {
  process.stdout.write(outs.pop() + "\n");
} else if (r.status === 137 || r.signal === "SIGKILL") {
  // Killed from outside (the OS under memory pressure, or a caller's memory cap).
  emit({ outcome: "exhausted", reason: "lean was killed (SIGKILL; out of memory?)" });
} else {
  emit({ outcome: "error", reason: `lean exited ${r.status}: ${(r.stderr ?? "").trim().slice(0, 2000)}` });
}
