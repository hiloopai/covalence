import assert from "node:assert/strict";
import test from "node:test";
import { coded, js, MemoryHost, readOnly, text } from "./support.mjs";

const { Cas, ProllyMap } = js;
const key = (n) => Uint8Array.of(n >> 8, n & 255);

test("empty and canonical maps, point lookup, and ordered ranges", async () => {
  const host = new MemoryHost();
  const cas = new Cas(host);
  const empty = await ProllyMap.empty(cas);
  assert.equal(await empty.len(), 0);
  assert.deepEqual(await empty.range(), []);
  assert.deepEqual(await empty.verify(), {
    root: empty.root, height: 0, entryCount: 0, nodeCount: 1, leafCount: 1, branchCount: 0,
  });
  const rows = [[text("aa"), null], [text("ab"), 3n], [text("b"), { flag: true }]];
  const built = await ProllyMap.build(cas, [...rows].reverse());
  assert.equal(built.root, (await ProllyMap.build(cas, rows)).root);
  assert.equal(empty.root, (await ProllyMap.build(cas, [])).root);
  await assert.rejects(ProllyMap.build(cas, [rows[0], rows[0]]), coded("invalid"));
  const read = new Cas(readOnly(host));
  const opened = await ProllyMap.open(read, built.root);
  read.free();
  assert.equal(await opened.len(), 3);
  assert.equal(await opened.get(text("ab")), 3);
  assert.equal(await opened.get(text("ac")), null);
  assert.equal(await opened.get(text("aa")), null);
  assert.equal(await opened.has(text("aa")), true);
  assert.equal(await opened.has(text("ac")), false);
  assert.equal(await opened.rank(text("ac")), 2);
  assert.equal(await opened.rank(text("aa")), 0);
  assert.deepEqual(await opened.range({ prefix: text("a"), start: text("ab"), limit: 1 }), [
    { key: text("ab"), value: 3 },
  ]);
  assert.deepEqual(await opened.range({ end: text("ab") }), [{ key: text("aa"), value: null }]);
  assert.deepEqual(await opened.range({ start: text("b"), prefix: text("a") }), []);
  assert.deepEqual(await opened.range({ limit: 0 }), []);
  const node = await opened.inspectNode();
  assert.equal(node.kind, "leaf");
  assert.equal(node.cid, opened.root);
  assert.deepEqual(node.entries, await opened.range());
  await assert.rejects(opened.range({ limit: 1.5 }), coded("invalid"));
  opened.free();
  built.free();
  empty.free();
  cas.free();
});

test("multi-node verification and diff skip shared subtrees on a read-only host", async () => {
  const storage = new MemoryHost();
  const writer = new Cas(storage);
  const rows = Array.from({ length: 8192 }, (_, n) => [key(n), n]);
  const left = await ProllyMap.build(writer, rows);
  const edited = rows.slice(1);
  edited[299] = [key(300), null];
  edited.push([key(8192), 8192]);
  const right = await ProllyMap.build(writer, edited);
  const host = readOnly(storage);
  const reader = new Cas(host);
  const before = await ProllyMap.open(reader, left.root);
  const after = await ProllyMap.open(reader, right.root);
  assert.deepEqual(await Promise.all([before.rank(key(4000)), before.get(key(8191))]), [4000, 8191]);
  assert.deepEqual(await before.range({ prefix: Uint8Array.of(4), limit: 2 }), [
    { key: key(1024), value: 1024 }, { key: key(1025), value: 1025 },
  ]);
  const root = await before.inspectNode();
  assert.equal(root.kind, "branch");
  assert.equal(root.children[0].count > 0, true);
  assert.equal((await before.inspectNode(root.children[0].cid)).cid, root.children[0].cid);
  host.reads.length = 0;
  const old = await before.verify();
  const oldReads = new Set(host.reads);
  host.reads.length = 0;
  const newer = await after.verify();
  const shared = host.reads.filter((key) => oldReads.has(key));
  assert.equal(old.entryCount, 8192);
  assert.equal(newer.entryCount, 8192);
  assert.equal(old.nodeCount, old.leafCount + old.branchCount);
  assert.ok(old.height > 0);
  assert.ok(shared.length > 1);
  await assert.rejects(before.verify(0), coded("store"));
  await assert.rejects(before.verify(old.nodeCount - 1), coded("store"));
  host.reads.length = 0;
  assert.deepEqual(await before.diff(after), [
    { kind: "removed", key: key(0), before: 0 },
    { kind: "changed", key: key(300), before: 300, after: null },
    { kind: "added", key: key(8192), after: 8192 },
  ]);
  const readDuringDiff = new Set(host.reads);
  assert.ok(shared.some((key) => !readDuringDiff.has(key)));
  assert.ok(host.reads.length < old.nodeCount, `diff read ${host.reads.length} blocks`);
  host.reads.length = 0;
  assert.deepEqual(await before.diff(before), []);
  assert.deepEqual(host.reads, []);
  assert.equal((await before.diff(after, { limit: 1 })).length, 1);
  for (const item of [before, after, left, right, reader, writer]) item.free();
});

test("missing and tampered descendants fail through the verified host boundary", async () => {
  const storage = new MemoryHost();
  const writer = new Cas(storage);
  const map = await ProllyMap.build(writer, Array.from({ length: 1024 }, (_, n) => [key(n), n]));
  const host = readOnly(storage);
  const reader = new Cas(host);
  const opened = await ProllyMap.open(reader, map.root);
  const rootKey = host.reads[0];
  assert.equal(host.reads.length, 1);
  const node = await opened.inspectNode();
  assert.equal(node.kind, "branch");
  const child = node.children.at(-1);
  host.reads.length = 0;
  await opened.inspectNode(child.cid);
  const childKey = host.reads[0];
  const original = storage.map.get(childKey);
  storage.map.delete(childKey);
  host.reads.length = 0;
  await assert.rejects(opened.verify(), coded("invalid"));
  assert.equal(host.reads.filter((key) => key === childKey).length, 1);
  storage.map.set(childKey, Uint8Array.of(0));
  await assert.rejects(opened.inspectNode(child.cid), coded("integrity"));
  await assert.rejects(opened.verify(), coded("integrity"));
  storage.map.delete(rootKey);
  await assert.rejects(ProllyMap.open(reader, map.root), coded("invalid"));
  await assert.rejects(ProllyMap.empty(reader), coded("store"));
});

test("diff works across separate hosts and preserves host error causes", async () => {
  const leftStorage = new MemoryHost();
  const rightStorage = new MemoryHost();
  const leftCas = new Cas(leftStorage);
  const rightCas = new Cas(rightStorage);
  const left = await ProllyMap.build(leftCas, [[key(1), 1]]);
  const right = await ProllyMap.build(rightCas, [[key(2), 2]]);
  assert.deepEqual(await left.diff(right), [
    { kind: "removed", key: key(1), before: 1 },
    { kind: "added", key: key(2), after: 2 },
  ]);
  const cause = new Error("backend unavailable");
  const read = readOnly(leftStorage);
  const cas = new Cas({ ...read, get() { throw cause; } });
  await assert.rejects(ProllyMap.open(cas, left.root), coded("store", cause));
});
