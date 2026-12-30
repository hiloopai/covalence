// This subpath must also load in Workers that forbid dynamic Wasm compilation.
const MAX_U32 = 0xffff_ffff;

export class WasmError extends Error {
  constructor(kind, cause) {
    super(kind, { cause });
    this.kind = kind;
    const category = ["Unsupported", "Trap", "Host"].includes(kind) ? kind : "Invalid";
    this.name = category + "Error";
    this.code = category.toLowerCase();
  }
}

function requireSupport(condition) {
  if (!condition) throw new WasmError("Unsupported");
}

// The engine has validated this exact private copy. Walk the binary to
// exclude extensions and inspect types absent from Module.exports(). Skip
// immediates, custom sections and data so arbitrary bytes there stay opaque.
function checkProfile(bytes) {
  let p = 8;
  function byte() {
    if (p >= bytes.length) throw new WasmError("InvalidModule");
    return bytes[p++];
  }
  // Only u32 fields use the result. For signed constants skip the whole LEB.
  function leb() {
    let value = 0, shift = 0, b;
    do {
      b = byte();
      value |= (b & 127) << shift;
      shift += 7;
    } while (b & 128);
    return value >>> 0;
  }
  function endOffset() {
    const length = leb();
    return p + length;
  }
  function vector(item) {
    for (let n = leb(); n > 0; n--) item();
  }
  function numeric(type) {
    requireSupport(type >= 0x7c && type <= 0x7f);
    return ["f64", "f32", "i64", "i32"][type - 0x7c];
  }
  function limits() {
    const flags = byte();
    requireSupport(flags <= 1);
    leb();
    if (flags) leb();
  }
  function instruction() {
    const op = byte();
    if (op >= 0x02 && op <= 0x04) {
      const block = byte();
      if (block !== 0x40) numeric(block);
    } else if (op === 0x0e) {
      vector(leb);
      leb();
    } else if (op === 0x11) {
      leb();
      requireSupport(byte() === 0);
    } else if (op >= 0x28 && op <= 0x3e) {
      requireSupport(leb() < 64);
      leb();
    } else if (op === 0x3f || op === 0x40) {
      requireSupport(byte() === 0);
    } else if (op === 0x43 || op === 0x44) {
      p += op === 0x43 ? 4 : 8;
    } else if ([0x0c, 0x0d, 0x10, 0x41, 0x42].includes(op) ||
               (op >= 0x20 && op <= 0x24)) {
      leb();
    } else {
      requireSupport([0, 1, 5, 0x0b, 0x0f, 0x1a, 0x1b].includes(op) ||
                (op >= 0x45 && op <= 0xbf));
    }
  }
  function initializer() {
    instruction();
    requireSupport(byte() === 0x0b);
  }

  const decoder = new TextDecoder("utf-8", { ignoreBOM: true });
  const types = [], functions = [];
  const signatures = new Map([
    ["_initialize", "->"],
    ["alloc", "i32->i32"],
    ["evaluate", "i32,i32->i64"],
  ]);
  while (p < bytes.length) {
    const id = byte();
    const end = endOffset();
    switch (id) {
      case 0: case 2: case 8: // custom, empty imports, start
        p = end;
        break;
      case 1:
        vector(() => {
          requireSupport(byte() === 0x60);
          const params = [];
          vector(() => params.push(numeric(byte())));
          const results = leb();
          requireSupport(results <= 1);
          types.push(params.join(",") + "->" + (results ? numeric(byte()) : ""));
        });
        break;
      case 3:
        vector(() => functions.push(types[leb()]));
        break;
      case 4: case 5: {
        const count = leb();
        requireSupport(count <= 1);
        if (count) {
          if (id === 4) requireSupport(byte() === 0x70);
          limits();
        }
        break;
      }
      case 6:
        vector(() => { numeric(byte()); byte(); initializer(); });
        break;
      case 7:
        vector(() => {
          const stop = endOffset();
          const name = decoder.decode(bytes.subarray(p, stop));
          p = stop;
          const kind = byte(), index = leb();
          if (signatures.has(name) && (kind !== 0 || functions[index] !== signatures.get(name))) {
            throw new WasmError("InvalidAbi");
          }
        });
        break;
      case 9: case 11:
        vector(() => {
          requireSupport(leb() === 0);
          initializer();
          if (id === 9) vector(leb);
          else p = endOffset();
        });
        break;
      case 10:
        vector(() => {
          const stop = endOffset();
          vector(() => { leb(); numeric(byte()); });
          while (p < stop) instruction();
          requireSupport(p === stop);
        });
        break;
      default:
        throw new WasmError("Unsupported");
    }
    requireSupport(p === end);
  }
}

function checkExports(module) {
  if (WebAssembly.Module.imports(module).length) throw new WasmError("ForbiddenImport");
  const exports = new Map(WebAssembly.Module.exports(module).map(e => [e.name, e.kind]));
  if (exports.get("memory") !== "memory" || exports.get("alloc") !== "function" ||
      exports.get("evaluate") !== "function" ||
      (exports.has("_initialize") && exports.get("_initialize") !== "function")) {
    throw new WasmError("InvalidAbi");
  }
}

function range(memory, pointer, length) {
  const buffer = memory.buffer;
  const end = pointer + length;
  if (end > MAX_U32 || end > buffer.byteLength) throw new WasmError("OutOfBounds");
  return new Uint8Array(buffer, pointer, length);
}

function exchange(module, input, outputBytes) {
  const { memory, _initialize, alloc, evaluate } = new WebAssembly.Instance(module).exports;
  // A loader-supplied module is opaque. Check every observable ABI property
  // even when no original binary is available.
  requireSupport(memory.buffer instanceof ArrayBuffer);
  if (alloc.length !== 1 || evaluate.length !== 2 ||
      (_initialize !== undefined && _initialize.length !== 0)) {
    throw new WasmError("InvalidAbi");
  }
  if (_initialize?.() !== undefined) throw new WasmError("InvalidAbi");
  const ptr = alloc(input.byteLength);
  if (!Number.isInteger(ptr)) throw new WasmError("InvalidAbi");
  range(memory, ptr >>> 0, input.byteLength).set(input);
  const packed = evaluate(ptr, input.byteLength);
  if (typeof packed !== "bigint") throw new WasmError("InvalidAbi");
  const length = Number(BigInt.asUintN(32, packed));
  if (length > outputBytes) throw new WasmError("OutputLimit");
  const pointer = Number(BigInt.asUintN(64, packed) >> 32n);
  return range(memory, pointer, length).slice();
}

function ceiling(value) {
  if (!Number.isInteger(value) || value < 0 || value > MAX_U32) throw new WasmError("Host");
  return value;
}

function options(value, allowed) {
  // Fail closed on every unrecognized request, including fuel and memory.
  requireSupport(value != null && typeof value === "object" &&
    [null, Object.prototype].includes(Object.getPrototypeOf(value)) &&
    Reflect.ownKeys(value).every(key => allowed.includes(key)));
}

function prepare(source, moduleBytes) {
  if (source instanceof WebAssembly.Module) {
    requireSupport(moduleBytes === undefined);
    checkExports(source);
    return source;
  }
  if (!(source instanceof Uint8Array)) throw new WasmError("InvalidModule");
  if (source.byteLength > (moduleBytes ?? 8 << 20)) throw new WasmError("CompileLimit");
  const bytes = new Uint8Array(source);
  const module = new WebAssembly.Module(bytes);
  checkExports(module);
  checkProfile(bytes);
  return module;
}

function classify(cause) {
  if (cause instanceof WasmError) return cause;
  if (cause instanceof WebAssembly.CompileError) return new WasmError("InvalidModule", cause);
  if (cause instanceof TypeError) return new WasmError("InvalidAbi", cause);
  if (cause instanceof WebAssembly.RuntimeError) {
    const bounds = /^(memory access|table index) out of bounds$/.test(cause.message);
    return new WasmError(bounds ? "OutOfBounds" : "Trap", cause);
  }
  return new WasmError("Host", cause);
}

function operation(onSpan, name, work) {
  let failure;
  try {
    return work();
  } catch (cause) {
    failure = classify(cause);
    throw failure;
  } finally {
    if (onSpan) {
      const attributes = {
        "covalence.provider": "webassembly",
        "covalence.outcome": failure ? "error" : "ok",
      };
      if (failure) attributes["error.type"] = failure.kind;
      // An observer cannot change the execution result.
      try { onSpan(name, attributes); } catch {}
    }
  }
}

export class WasmRuntime {
  #moduleBytes;
  #inputBytes;
  #outputBytes;
  #onSpan;

  constructor(limits = {}, onSpan) {
    options(limits, ["moduleBytes", "inputBytes", "outputBytes"]);
    const { moduleBytes, inputBytes = 1 << 20, outputBytes = 1 << 20 } = limits;
    this.#moduleBytes = moduleBytes === undefined ? undefined : ceiling(moduleBytes);
    this.#inputBytes = ceiling(inputBytes);
    this.#outputBytes = ceiling(outputBytes);
    this.#onSpan = onSpan;
  }

  compile(source) {
    const onSpan = this.#onSpan;
    const module = operation(onSpan, "wasm.compile", () => prepare(source, this.#moduleBytes));
    const inputBytes = this.#inputBytes, outputBytes = this.#outputBytes;
    return Object.freeze({
      run(input, budget = {}) {
        return operation(onSpan, "wasm.run", () => {
          options(budget, []);
          if (!(input instanceof Uint8Array) || input.byteLength > inputBytes) {
            throw new WasmError("OutOfBounds");
          }
          return exchange(module, input, outputBytes);
        });
      },
    });
  }
}
