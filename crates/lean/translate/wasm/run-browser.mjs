#!/usr/bin/env node
// Real-browser runner over WebDriver (optional, off by default; #634).
// Same JSON output as run-node.mjs: shell-harness.js is evaluated in a blank
// page and runs the calls with the module bytes passed in as base64.
//
// Usage: node tools/wasm-lean/run-browser.mjs --browser safari|firefox <file.wasm|file.wat> <export> [args...]
//        node tools/wasm-lean/run-browser.mjs --browser safari|firefox <file> --batch < calls.txt
//        node tools/wasm-lean/run-browser.mjs --check     (report which browsers are usable)
//
// Safari: drives Safari through `safaridriver` ($SAFARIDRIVER, default
// /usr/bin/safaridriver). It needs a one-time setup by the user, which this
// script never does itself: `safaridriver --enable` (asks for an admin
// password) and Safari > Settings > Advanced > "Show features for web
// developers", then Develop > "Allow Remote Automation".
// Firefox: drives headless Firefox through `geckodriver` ($GECKODRIVER or on
// PATH) and the Firefox binary ($FIREFOX, default
// /Applications/Firefox.app/Contents/MacOS/firefox). When either is missing
// the runner prints `{"outcome":"unsupported","reason":"... not available ..."}`.
//
// No feature gating here: the browser runner is for spot checks of modules the
// shells (run-jsc.mjs, run-spidermonkey.mjs) flag, not for fuzz batches.
import { spawn, spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { createServer } from "node:net";
import { join } from "node:path";
import { HERE, binaryOf, emit, signatures } from "./common.mjs";
import { planCalls } from "./shell-runner.mjs";

const SAFARIDRIVER = process.env.SAFARIDRIVER ??
  ["/usr/bin/safaridriver", "/System/Cryptexes/App/usr/bin/safaridriver"].find(existsSync) ?? "/usr/bin/safaridriver";
const FIREFOX = process.env.FIREFOX ?? "/Applications/Firefox.app/Contents/MacOS/firefox";
const SAFARI_SETUP = `Safari WebDriver is not enabled. One-time setup (the user must do this; this script never does):
  1. sudo safaridriver --enable
  2. Safari > Settings > Advanced: check "Show features for web developers"
  3. Safari > Develop menu: check "Allow Remote Automation"`;

function which(cmd) {
  const r = spawnSync("/usr/bin/which", [cmd], { encoding: "utf8" });
  return r.status === 0 ? r.stdout.trim() : null;
}
function geckodriver() { return process.env.GECKODRIVER ?? which("geckodriver"); }

function freePort() {
  return new Promise((res) => { const s = createServer(); s.listen(0, "127.0.0.1", () => { const p = s.address().port; s.close(() => res(p)); }); });
}

async function wd(port, method, path, body) {
  const r = await fetch(`http://127.0.0.1:${port}${path}`, {
    method, headers: { "content-type": "application/json" }, body: body ? JSON.stringify(body) : undefined,
  });
  const j = await r.json().catch(() => ({}));
  if (!r.ok || j.value?.error) {
    throw Object.assign(new Error(j.value?.message ?? `${method} ${path}: HTTP ${r.status}`), { wd: j.value?.error });
  }
  return j.value;
}

/** Start a driver, open a session; returns { port, id, stop }. */
async function startSession(browser) {
  let cmd, args, caps;
  if (browser === "safari") {
    if (!existsSync(SAFARIDRIVER)) throw Object.assign(new Error(`safaridriver not available at ${SAFARIDRIVER}`), { outcome: "unsupported" });
    cmd = SAFARIDRIVER; caps = { browserName: "safari" };
  } else if (browser === "firefox") {
    const gd = geckodriver();
    if (!gd || !existsSync(FIREFOX)) {
      throw Object.assign(new Error(`headless Firefox not available (geckodriver: ${gd ?? "not found"}, Firefox: ${existsSync(FIREFOX) ? FIREFOX : "not installed"}); ` +
        "install Firefox and geckodriver (e.g. `brew install --cask firefox` and `brew install geckodriver`)"), { outcome: "unsupported" });
    }
    cmd = gd; caps = { browserName: "firefox", "moz:firefoxOptions": { binary: FIREFOX, args: ["-headless"] } };
  } else {
    throw Object.assign(new Error(`unknown browser ${browser} (safari, firefox)`), { outcome: "error" });
  }
  const port = await freePort();
  const p = spawn(cmd, browser === "safari" ? ["-p", String(port)] : ["--port", String(port)], { stdio: "ignore" });
  const stop = () => { try { p.kill(); } catch {} };
  for (let k = 0; ; k++) {
    try { await wd(port, "GET", "/status"); break; } catch (e) {
      if (k > 50) { stop(); throw Object.assign(new Error(`${cmd} did not start`), { outcome: "unsupported" }); }
      await new Promise((r) => setTimeout(r, 100));
    }
  }
  try {
    const s = await wd(port, "POST", "/session", { capabilities: { alwaysMatch: caps } });
    return { port, id: s.sessionId, stop };
  } catch (e) {
    stop();
    if (browser === "safari" && /remote automation|--enable|not enabled|allow/i.test(e.message)) {
      throw Object.assign(new Error(`${SAFARI_SETUP}\n  (safaridriver: ${e.message})`), { outcome: "unsupported" });
    }
    throw Object.assign(new Error(`${browser} session failed: ${e.message}`), { outcome: "unsupported" });
  }
}

export async function runInBrowser(browser, plan, bytes) {
  const s = await startSession(browser);
  try {
    await wd(s.port, "POST", `/session/${s.id}/url`, { url: "about:blank" });
    const script = readFileSync(join(HERE, "shell-harness.js"), "utf8") +
      "\nreturn silmarilRunPlan(arguments[0], Uint8Array.from(atob(arguments[1]), function (c) { return c.charCodeAt(0); }));";
    const lines = await wd(s.port, "POST", `/session/${s.id}/execute/sync`, { script, args: [plan, Buffer.from(bytes).toString("base64")] });
    return lines.map((l) => JSON.parse(l));
  } finally {
    await wd(s.port, "DELETE", `/session/${s.id}`).catch(() => {});
    s.stop();
  }
}

async function check() {
  for (const b of ["safari", "firefox"]) {
    try { const s = await startSession(b); await wd(s.port, "DELETE", `/session/${s.id}`).catch(() => {}); s.stop(); console.log(`${b}: available`); }
    catch (e) { console.log(`${b}: not available\n  ${e.message.replace(/\n/g, "\n  ")}`); }
  }
}

const argv = process.argv.slice(2);
if (argv[0] === "--check") { await check(); process.exit(0); }
let browser = null;
const rest = [];
for (let i = 0; i < argv.length; i++) { if (argv[i] === "--browser") browser = argv[++i]; else rest.push(argv[i]); }
const [file, name, ...rawArgs] = rest;
if (!browser || !file || !name) {
  console.error("usage: run-browser.mjs --browser safari|firefox <file.wasm|file.wat> <export> [args...] | --batch | --check");
  process.exit(64);
}
let n = 1;
try {
  const { bytes, path } = binaryOf(file);
  const sig = signatures(path);
  const lines = name === "--batch"
    ? readFileSync(0, "utf8").split("\n").map((l) => l.trim()).filter((l) => l).map((l) => l.split(/\s+/))
    : [[name, ...rawArgs]];
  n = lines.length;
  const calls = planCalls(sig, lines);
  const good = calls.filter((c) => !c.error);
  const res = good.length ? await runInBrowser(browser, { spectest: !!sig.importsSpectest, calls: good }, bytes) : [];
  let k = 0;
  for (const c of calls) emit(c.error ? { outcome: "error", reason: c.error } : res[k++]);
} catch (e) {
  for (let k = 0; k < n; k++) emit({ outcome: e.outcome ?? "error", reason: String(e?.message ?? e) });
}
