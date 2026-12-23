import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { coded, js } from "./support.mjs";

const vectors = JSON.parse(
  await readFile(new URL("../../app/tasks/tests/vectors.json", import.meta.url), "utf8"),
);

/** DASL JSON as the binding's values. */
const fromJson = (value) => {
  if (Array.isArray(value)) return value.map(fromJson);
  if (value === null || typeof value !== "object") return value;
  if ("$link" in value) return { "/": value.$link };
  if ("$bytes" in value) return new Uint8Array(Buffer.from(value.$bytes, "base64"));
  return Object.fromEntries(Object.entries(value).map(([key, field]) => [key, fromJson(field)]));
};
const vector = (record) => vectors.find((v) => v.record === record);
const root = vector("task").cid;

test("records match the shared Rust vectors", () => {
  assert.equal(new Set(vectors.map((v) => v.record)).size, 9);
  for (const { record, cid, value } of vectors) {
    const fields = fromJson(value);
    const encoded = js.encodeTaskRecord(record, fields);
    assert.equal(encoded.cid, cid, record);
    assert.deepEqual(js.decodeTaskRecord(record, cid, encoded.bytes), fields);
    assert.throws(() => js.encodeTaskRecord(record, { ...fields, extra: 1 }), coded("invalid"));
    const other = record === "item" ? "task" : "item";
    assert.throws(() => js.decodeTaskRecord(other, cid, encoded.bytes), coded("invalid"));
    encoded.bytes[encoded.bytes.length - 1] ^= 1;
    assert.throws(() => js.decodeTaskRecord(record, cid, encoded.bytes), coded("integrity"));
  }
  assert.throws(() => js.encodeTaskRecord("nothing", {}), coded("invalid"));
});

test("new roots are distinct and retries keep their identity", () => {
  const { cid: spec, value } = vector("spec");
  const run = js.newTaskRoot(spec);
  const id = js.encodeTaskRecord("task", run).cid;
  assert.equal(js.encodeTaskRecord("task", run).cid, id);
  assert.notEqual(js.encodeTaskRecord("task", js.newTaskRoot(spec)).cid, id);

  const environment = value.environment.$link;
  const sandbox = js.taskSandboxRoot(run, environment);
  assert.deepEqual(sandbox, {
    kind: "sandbox", environment: { "/": environment }, task: { "/": id }, nonce: run.nonce,
  });
  assert.equal(js.newSandboxRoot(environment).task, undefined);
  assert.throws(() => js.newTaskRoot("bafy"), coded("invalid"));
});

test("a lifecycle refuses what its state does not allow", () => {
  const task = new js.TaskLifecycle(root);
  const link = { "/": root };
  assert.equal(task.state, undefined);
  assert.throws(() => task.admit("suspended"), coded("conflict"));
  assert.throws(() => task.admit("queued"), coded("invalid"));
  task.apply({ kind: "requested", root: link, state: "ready", expiresAt: "2026-01-31T09:30:00Z" });
  assert.equal(task.state, "queued");
  assert.equal(task.admit("ready"), false);
  task.apply({ kind: "settled", state: "ready" });
  const item = vector("item").cid;
  task.apply({ kind: "linked", item: { "/": item } });
  assert.throws(() => task.apply({ kind: "requested", root: link, state: "closed" }), coded("invalid"));
  task.apply({ kind: "requested", root: link, state: "closed", reason: "stopped" });
  assert.throws(() => task.apply({ kind: "settled", state: "ready" }), coded("conflict"));
  assert.deepEqual(
    [task.root, task.state, task.isSettled, task.reason, task.expiresAt, task.items],
    [root, "closed", false, "stopped", "2026-01-31T09:30:00Z", [item]],
  );
  task.free();
});

test("views are checked", () => {
  const head = vector("event").cid;
  const view = {
    id: root, state: "ready", expiresAt: "2026-01-31T09:30:00Z", canSuspend: true,
    services: [{ name: "acp", transports: ["wt", "ws", "webrtc"] }], head, position: 3,
  };
  assert.deepEqual(js.parseTaskView(JSON.stringify(view)), view);
  assert.throws(() => js.parseTaskView(JSON.stringify({ ...view, extra: 1 })), coded("invalid"));
  assert.throws(() => js.parseTaskView("{"), coded("invalid"));
  assert.throws(() => js.parseTaskView(JSON.stringify({ ...view, position: 2 ** 53 })), coded("invalid"));
});

test("rich sandbox grants round trip and turns cannot overlap", () => {
  const requirements = {
    gpu: { model: "H100", count: 1 },
    mounts: [{ volume: "data", target: "/data", read_only: true }],
    extensions: { "example.com/region": "eu" },
  };
  const fields = { "cpu-millis": 500, "memory-mib": 2048, "https-hosts": [], requirements };
  const { cid, bytes } = js.encodeTaskRecord("policy", fields);
  assert.deepEqual(js.decodeTaskRecord("policy", cid, bytes), fields);

  const task = new js.TaskLifecycle(root);
  const input = { "/": vector("item").cid };
  task.apply({ kind: "requested", root: { "/": root }, state: "ready", expiresAt: "2027-01-01T00:00:00Z" });
  task.apply({ kind: "settled", state: "ready" });
  task.apply({ kind: "began", turn: 1, input });
  assert.throws(() => task.apply({ kind: "began", turn: 2, input }), coded("conflict"));
  assert.equal(task.active, 1);
  task.apply({ kind: "finished", turn: 1 });
  assert.equal(task.active, undefined);
  assert.equal(task.turns, 1);
  task.free();
});
