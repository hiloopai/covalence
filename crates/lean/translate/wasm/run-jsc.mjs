#!/usr/bin/env node
// JavaScriptCore (Safari's engine) runner, same JSON output as run-node.mjs.
//
// Usage: node tools/wasm-lean/run-jsc.mjs <file.wasm|file.wat> <export> [args...]
//        node tools/wasm-lean/run-jsc.mjs <file> --validate
//        node tools/wasm-lean/run-jsc.mjs <file> --batch < calls.txt
// Runs shell-harness.js in the macOS `jsc` shell ($JSC overrides the path)
// with memory64 and relaxed SIMD enabled (shell-runner.mjs). v128 cannot cross
// the JS boundary and is reported as unsupported.
import { main } from "./shell-runner.mjs";
await main("jsc");
