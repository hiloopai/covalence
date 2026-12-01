// Shell-agnostic WebAssembly call harness for the JS engine runners
// (run-jsc.mjs: JavaScriptCore, run-spidermonkey.mjs: SpiderMonkey, and the
// WebDriver path of run-browser.mjs). Plain ES2020 script: no modules, no Node
// APIs, so the same file runs in `jsc`, `js` (SpiderMonkey) and a browser page.
//
// Shell usage: <shell> shell-harness.js [--] <plan.json>
//   plan = { wasm: "<path>", spectest: bool, validate?: bool,
//            calls: [{ name, params: [type], results: [type], args: ["type:0xBITS"] }] }
// Prints one JSON line per call (the run-node.mjs format):
//   {"outcome":"values","values":["i32:0x0000002a"]} or
//   {"outcome":"trap"|"exception"|"exhausted"|"invalid"|"unlinkable"|"unsupported"|"error","reason":"..."}
// Every call gets a fresh instance. With `validate`, prints one
// {"outcome":"valid"|"invalid"} line instead.
//
// Browser usage: evaluate this file, then `silmarilRunPlan(plan, bytes)`
// returns the array of result lines.
"use strict";

// Script arguments: SpiderMonkey `scriptArgs`, JSC the global `arguments`
// (read here, at top level: inside a function `arguments` is that function's).
var silmarilShellArgs = typeof scriptArgs !== "undefined" ? scriptArgs
  : typeof arguments !== "undefined" ? arguments : [];

var silmarilRunPlan = (function () {
  var WIDTH = { i32: 32, i64: 64, f32: 32, f64: 64, v128: 128 };
  var dv = new DataView(new ArrayBuffer(8));

  function hex(bits, w) {
    var s = BigInt.asUintN(w, bits).toString(16);
    while (s.length < w / 4) s = "0" + s;
    return "0x" + s;
  }
  function show(type, bits) { return type + ":" + hex(bits, WIDTH[type]); }
  function fail(outcome, reason) { var e = new Error(reason); e.outcome = outcome; return e; }

  function toJS(arg) {
    var i = arg.indexOf(":"), type = arg.slice(0, i), v = arg.slice(i + 1);
    if (type === "ref" && v === "null") return null;
    var b = BigInt(v);
    switch (type) {
      case "i32": return Number(BigInt.asIntN(32, b));
      case "i64": return BigInt.asIntN(64, b);
      case "f32": dv.setUint32(0, Number(BigInt.asUintN(32, b))); return dv.getFloat32(0);
      case "f64": dv.setBigUint64(0, BigInt.asUintN(64, b)); return dv.getFloat64(0);
      default: throw fail("unsupported", type + " arguments cannot cross the JS boundary");
    }
  }

  function fromJS(type, v) {
    switch (type) {
      case "i32": return show("i32", BigInt(v >>> 0));
      case "i64": return show("i64", BigInt.asUintN(64, v));
      case "f32": dv.setFloat32(0, v); return show("f32", BigInt(dv.getUint32(0)));
      case "f64": dv.setFloat64(0, v); return show("f64", dv.getBigUint64(0));
      case "ref": return v === null ? "ref:null" : typeof v === "function" ? "ref:func" : "ref:nonnull";
      default: throw fail("unsupported", type + " results cannot cross the JS boundary");
    }
  }

  function message(e) {
    if (e === null || e === undefined) return String(e);
    return typeof e === "object" && "message" in e ? String(e.message) : String(e);
  }

  function classify(e) {
    var msg = message(e);
    if (e && e.outcome) return { outcome: e.outcome, reason: msg };
    if (e instanceof WebAssembly.CompileError) return { outcome: "invalid", reason: msg };
    if (e instanceof WebAssembly.LinkError) return { outcome: "unlinkable", reason: msg };
    // Allocation failures are resource exhaustion, not traps (e.g. a huge array.new).
    if (/out of memory|too large|allocation (failed|size)|allocate/i.test(msg)) {
      return { outcome: "exhausted", reason: msg };
    }
    // JSC: RangeError "Maximum call stack size exceeded."; SpiderMonkey:
    // InternalError "too much recursion".
    if (/call stack|too much recursion|stack overflow/i.test(msg)) {
      return { outcome: "exhausted", reason: msg };
    }
    if (e instanceof WebAssembly.RuntimeError) return { outcome: "trap", reason: msg };
    if (typeof WebAssembly.Exception === "function" && e instanceof WebAssembly.Exception) {
      return { outcome: "exception", reason: "uncaught exception" };
    }
    // A TypeError at an export call is the JS API refusing a value at the
    // boundary (v128, exnref, a non-JS-representable reference type).
    if (e instanceof TypeError) return { outcome: "unsupported", reason: msg };
    return { outcome: "error", reason: msg };
  }

  function spectest() {
    var nop = function () {};
    var f32 = new DataView(new ArrayBuffer(4)); f32.setUint32(0, 0x4426a666);
    var f64 = new DataView(new ArrayBuffer(8)); f64.setBigUint64(0, 0x4084d4cccccccccdn);
    var imports = {
      print: nop, print_i32: nop, print_i64: nop, print_f32: nop, print_f64: nop,
      print_i32_f32: nop, print_f64_f64: nop,
      global_i32: new WebAssembly.Global({ value: "i32", mutable: false }, 666),
      global_i64: new WebAssembly.Global({ value: "i64", mutable: false }, 666n),
      global_f32: new WebAssembly.Global({ value: "f32", mutable: false }, f32.getFloat32(0)),
      global_f64: new WebAssembly.Global({ value: "f64", mutable: false }, f64.getFloat64(0)),
      memory: new WebAssembly.Memory({ initial: 1, maximum: 2 }),
      table: new WebAssembly.Table({ element: "anyfunc", initial: 10, maximum: 20 }),
    };
    try {
      imports.table64 = new WebAssembly.Table({ element: "anyfunc", initial: 10n, maximum: 20n, address: "i64" });
    } catch (e) { /* no table64 in the JS API of this engine */ }
    return imports;
  }

  function runOne(mod, plan, c) {
    try {
      var types = c.params.concat(c.results);
      for (var k = 0; k < types.length; k++) {
        if (!(types[k] in WIDTH) && types[k] !== "ref") throw fail("unsupported", "type " + types[k]);
      }
      var inst = new WebAssembly.Instance(mod, plan.spectest ? { spectest: spectest() } : {});
      var fn = inst.exports[c.name];
      if (typeof fn !== "function") throw fail("error", "no function export '" + c.name + "'");
      if (c.args.length !== c.params.length) throw fail("error", "argument count does not match the export");
      var r = fn.apply(null, c.args.map(toJS));
      var rs = c.results.length === 1 ? [r] : c.results.length === 0 ? [] : Array.from(r);
      return { outcome: "values", values: rs.map(function (v, i) { return fromJS(c.results[i], v); }) };
    } catch (e) {
      return classify(e);
    }
  }

  // `each` (optional) receives every line as soon as it is known, so that a
  // shell that crashes part way still reports the calls before the crash.
  return function runPlan(plan, bytes, each) {
    var lines = [];
    function put(l) { lines.push(l); if (each) each(l); }
    if (plan.validate) {
      var ok;
      try { ok = WebAssembly.validate(bytes); } catch (e) { ok = false; }
      put(JSON.stringify({ outcome: ok ? "valid" : "invalid" }));
      return lines;
    }
    var mod;
    try { mod = new WebAssembly.Module(bytes); } catch (e) {
      var r = JSON.stringify(classify(e));
      plan.calls.forEach(function () { put(r); });
      return lines;
    }
    plan.calls.forEach(function (c) { put(JSON.stringify(runOne(mod, plan, c))); });
    return lines;
  };
})();

// ---------------------------------------------------------------- shell entry
(function () {
  if (typeof window !== "undefined") return; // browser: the caller invokes silmarilRunPlan
  var out = typeof print === "function" ? print : function (s) { console.log(s); };
  var args = Array.prototype.slice.call(silmarilShellArgs).filter(function (a) { return a !== "--"; });
  function readText(p) {
    if (typeof read === "function") return read(p);
    if (typeof os === "object" && os.file) return os.file.readFile(p);
    throw new Error("no file reading function in this shell");
  }
  function readBinary(p) {
    if (typeof readbuffer === "function") return new Uint8Array(readbuffer(p));
    if (typeof read === "function") {
      var b = read(p, "binary");
      if (typeof b !== "string") return new Uint8Array(b);
    }
    if (typeof os === "object" && os.file) return os.file.readFile(p, "binary");
    throw new Error("no binary file reading function in this shell");
  }
  try {
    var plan = JSON.parse(readText(args[0]));
    silmarilRunPlan(plan, readBinary(plan.wasm), out);
  } catch (e) {
    out(JSON.stringify({ outcome: "error", reason: "harness: " + (e && e.message ? e.message : String(e)) }));
  }
})();
