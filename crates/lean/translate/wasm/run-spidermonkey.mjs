#!/usr/bin/env node
// SpiderMonkey (Firefox's engine) runner, same JSON output as run-node.mjs.
//
// Usage: node tools/wasm-lean/run-spidermonkey.mjs <file.wasm|file.wat> <export> [args...]
//        node tools/wasm-lean/run-spidermonkey.mjs <file> --validate
//        node tools/wasm-lean/run-spidermonkey.mjs <file> --batch < calls.txt
// Runs shell-harness.js in Mozilla's `js` shell, installed by setup-browsers.sh
// ($SPIDERMONKEY overrides the path, else $JSSHELL_DIR/js). Shell flags are in
// shell-runner.mjs. v128 cannot cross the JS boundary and is reported as unsupported.
import { main } from "./shell-runner.mjs";
await main("spidermonkey");
