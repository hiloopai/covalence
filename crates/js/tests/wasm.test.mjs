import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { resolve } from "node:path";
import { test } from "node:test";
import { pathToFileURL } from "node:url";
import { Worker } from "node:worker_threads";

const pkg = resolve(process.env.COVALENCE_JS ?? "target/glu/js");
const entry = pathToFileURL(resolve(pkg, "wasm.js"));
const { WasmRuntime, WasmError } = await import(entry);
const directory = new URL("../../lib/wasm/tests/vectors/", import.meta.url);
const file = name => readFile(new URL(name, directory));
const rows = (await file("core-v1.jsonl")).toString().trim().split("\n").map(JSON.parse);
const decode = hex => Buffer.from(hex ?? "", "hex");
const encode = data => Buffer.from(data).toString("hex");

function error(kind) {
  return e => {
    assert.ok(e instanceof WasmError);
    assert.equal(e.kind, kind);
    assert.equal(e.message, kind);
    assert.equal(e.name, e.code[0].toUpperCase() + e.code.slice(1) + "Error");
    if (kind === "Unsupported") assert.equal(e.code, "unsupported");
    return true;
  };
}

// Structured cloning shares the compiled module across actual isolates.
function concurrent(module, input) {
  return new Promise((resolve, reject) => {
    const worker = new Worker(`
      const { workerData, parentPort } = require("node:worker_threads");
      const { entry, module: guest, input } = workerData;
      import(entry).then(({ WasmRuntime }) => {
        parentPort.postMessage(new WasmRuntime().compile(guest).run(input));
      });
    `, { eval: true, workerData: { entry: entry.href, module, input } });
    worker.once("message", resolve);
    worker.once("error", reject);
  });
}

for (const v of rows) {
  test(`core v1: ${v.name}`, async t => {
    const bytes = await file(v.module);
    if (["verified_cache", "native_artifacts"].includes(v.requires)) {
      return t.skip(v.requires);
    }
    const limits = {};
    for (const key of ["input", "output", "module", "memory"]) {
      if (key + "_bytes" in v) limits[key + "Bytes"] = v[key + "_bytes"];
    }
    if ("table_elements" in v) limits.tableElements = v.table_elements;
    if (v.requires === "store_limits") {
      assert.throws(() => new WasmRuntime(limits), error("Unsupported"));
      return;
    }
    const spans = [];
    const runtime = new WasmRuntime(limits, (name, attrs) => spans.push([name, attrs]));
    const input = decode(v.input);
    if (v.requires === "interrupts") {
      const budget = {};
      if ("fuel" in v) budget.fuel = v.fuel;
      if ("cpu_ms" in v) budget.cpuMs = v.cpu_ms;
      if ("deadline_ms" in v) budget.deadlineMs = v.deadline_ms;
      if ("cancel_ms" in v) budget.signal = v.cancel_ms ? AbortSignal.timeout(v.cancel_ms) : AbortSignal.abort();
      const compiled = runtime.compile(bytes);
      // A regression must fail without entering any of the infinite loops.
      const original = WebAssembly.Instance;
      try {
        WebAssembly.Instance = new Proxy(original, {
          construct() { throw new Error("guest started before budget check"); },
        });
        assert.throws(() => compiled.run(input, budget), error("Unsupported"));
      } finally {
        WebAssembly.Instance = original;
      }
      return;
    }

    let compiled;
    const invoke = () => {
      compiled = runtime.compile(bytes);
      return encode(compiled.run(input));
    };
    if (v.error) {
      assert.throws(invoke, error(v.error));
      if (v.then) assert.equal(encode(compiled.run(decode(v.then.input))), v.then.output);
    } else if (v.requires === "canonical_nan") {
      const actual = invoke();
      // Engines may canonicalize or propagate this quiet NaN's payload.
      assert.ok([v.output, v.payload_nan].includes(actual), actual);
      t.diagnostic(`platform arithmetic NaN: ${actual}`);
    } else {
      assert.equal(invoke(), v.output);
      for (let i = 1; i < v.repeat; i++) assert.equal(encode(compiled.run(input)), v.output);
      if (v.parallel) {
        const module = new WebAssembly.Module(bytes);
        const answers = await Promise.all(Array.from({ length: v.parallel }, () => concurrent(module, input)));
        for (const answer of answers) assert.equal(encode(answer), v.output);
      }
    }
    if (v.trace) {
      assert.deepEqual(spans, [
        ["wasm.compile", { "covalence.provider": "webassembly", "covalence.outcome": "ok" }],
        ["wasm.run", {
          "covalence.provider": "webassembly",
          "covalence.outcome": v.trace,
          ...(v.error && { "error.type": v.error }),
        }],
      ]);
    }
  });
}

test("loader modules need no dynamic compilation and reject malformed exports", async () => {
  const runtime = new WasmRuntime();
  const load = async name => new WebAssembly.Module(await file(name + ".wasm"));
  const echo = await load("echo");
  const original = WebAssembly.Module;
  try {
    WebAssembly.Module = new Proxy(original, {
      construct() { throw new Error("dynamic compilation disabled"); },
    });
    assert.equal(encode(runtime.compile(echo).run(decode("ff00"))), "ff00");
  } finally {
    WebAssembly.Module = original;
  }
  for (const name of ["zero-alloc", "nonfunction-initialize", "wrong-alloc",
                      "wrong-initialize", "wrong-evaluate", "wrong-memory", "import"]) {
    const module = await load(name);
    assert.throws(() => runtime.compile(module).run(decode("")), error(
      name === "import" ? "ForbiddenImport" : "InvalidAbi",
    ));
  }
  assert.throws(() => new WasmRuntime({ moduleBytes: 1 }).compile(echo), error("Unsupported"));
});

test("errors retain the platform cause and expose a bounded message", async () => {
  const module = new WasmRuntime().compile(await file("diagnostic.wasm"));
  assert.throws(() => module.run(Buffer.from("secret")), e => {
    assert.ok(e.cause instanceof WebAssembly.RuntimeError);
    return error("Trap")(e);
  });
});

test("zero ceilings and unsupported requests fail before guest work", async () => {
  const bytes = await file("echo.wasm");
  const module = new WasmRuntime({ outputBytes: 0 }).compile(bytes);
  assert.equal(module.run(decode("")).length, 0);
  assert.throws(() => module.run(decode("ff")), error("OutputLimit"));
  assert.throws(() => module.run(decode(""), { fuel: 0 }), error("Unsupported"));
  assert.throws(() => new WasmRuntime({ memoryBytes: 0 }), error("Unsupported"));
  for (const outputBytes of [NaN, -1, 0.5, 2 ** 32]) {
    assert.throws(() => new WasmRuntime({ outputBytes }), WasmError);
  }
});

test("custom payloads stay opaque and compiled handles own the original bytes", async () => {
  const echo = await file("echo.wasm");
  // A custom section named x with SIMD, threads and GC opcode bytes as data.
  const bytes = Uint8Array.from([...echo, 0, 5, 1, 120, 0xfd, 0xfe, 0xfb]);
  const module = new WasmRuntime().compile(bytes);
  bytes.fill(0);
  const input = decode("ffaa");
  const answer = module.run(input);
  input.fill(0);
  module.run(input);
  assert.equal(encode(answer), "ffaa");
});
