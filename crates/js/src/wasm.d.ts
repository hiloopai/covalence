/** Stable failure kinds shared with the native Wasm binding. */
export type WasmErrorKind =
  | "InvalidModule" | "ForbiddenImport" | "InvalidAbi" | "MemoryLimit"
  | "OutputLimit" | "OutOfBounds" | "OutOfFuel" | "CpuLimit"
  | "DeadlineExceeded" | "Cancelled" | "Trap" | "Unsupported"
  | "CompileLimit" | "Host";

/** A platform execution failure with the original engine exception as cause. */
export class WasmError extends Error {
  /** The specific failure shared across languages. */
  readonly kind: WasmErrorKind;
  /** The JavaScript error category. */
  readonly code: "invalid" | "unsupported" | "trap" | "host";
  /** The original exception, if the engine threw one. */
  readonly cause?: unknown;
  constructor(kind: WasmErrorKind, cause?: unknown);
}

/** Byte ceilings applied by the adapter. */
export interface Limits {
  /** Maximum binary size, default 8 MiB for bytes. Unsupported for opaque modules. */
  moduleBytes?: number;
  /** Maximum input size, default 1 MiB. */
  inputBytes?: number;
  /** Maximum output size, default 1 MiB. */
  outputBytes?: number;
  /** Linear memory growth limits always raise Unsupported. */
  memoryBytes?: number;
  /** Table growth limits always raise Unsupported. */
  tableElements?: number;
}

/** Platform engines reject explicit execution budgets before instantiation. */
export interface Budget {
  /** Instruction fuel is unavailable. */
  fuel?: number;
  /** Thread CPU interruption is unavailable. */
  cpuMs?: number;
  /** Wall clock interruption is unavailable. */
  deadlineMs?: number;
  /** Synchronous guest execution cannot be cancelled. */
  signal?: AbortSignal;
}

/** A reusable template without any live guest state. */
export interface CompiledModule {
  /** Run in a fresh instance and return an owned copy of the answer. */
  run(input: Uint8Array, budget?: Budget): Uint8Array;
}

/** An import-free adapter using only the platform WebAssembly API. */
export class WasmRuntime {
  /** Set unsigned 32-bit byte ceilings and an optional synchronous span observer. */
  constructor(limits?: Limits, onSpan?: (
    name: "wasm.compile" | "wasm.run",
    attributes: Readonly<Record<string, string>>,
  ) => void);
  /** Compile bytes or accept a loader module already checked against core v1. */
  compile(source: Uint8Array | WebAssembly.Module): CompiledModule;
}
