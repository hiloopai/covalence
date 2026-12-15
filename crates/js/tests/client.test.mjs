import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import test from "node:test";
import { MemoryHost, coded, concat, js, putRecord, readAll, source, text } from "./support.mjs";

const sha256 = (data) => Uint8Array.from(createHash("sha256").update(data).digest());

test("a private write-through cache survives removal but cannot grant another client a hit", async () => {
  const host = new MemoryHost();
  const origin = new js.Cas(host);
  const cached = origin.withCache(5);
  const sibling = cached.withCache(5);
  try {
    const cid = await cached.put(text("hello"));
    host.map.clear();
    const bytes = await cached.get(cid);
    bytes.fill(0);
    assert.deepEqual(await cached.get(cid), text("hello"));
    assert.equal(await cached.size(cid), null);
    assert.equal(await cached.getStream(cid), null);
    assert.equal(await origin.get(cid), null);
    assert.equal(await sibling.get(cid), null);
    await cached.put(text("a"));
    assert.equal(await cached.get(cid), null); // Evicted by weight.
  } finally {
    sibling.free();
    cached.free();
    origin.free();
  }
});

test("short reads and repeat blocks round-trip through the shared manifest and bounded walk", async () => {
  const host = new MemoryHost();
  const origin = new js.Cas(host);
  const cas = origin.withCache(1024);
  try {
    const data = text("abcabcX");
    const hash = sha256(data);
    const body = source(["", "a", "bca", "bcX"].map(text));
    const cid = await cas.putFile(body, { size: data.length, sha256: hash, blockSize: 3 });
    assert.equal(cid, "bafyr4iepwenchv6xkcanwrfiadid2bwp3r7tip5dvoon6h4tf74fkjsooq");
    const first = js.blake3Cid(text("abc"));
    const last = js.blake3Cid(text("X"));
    const wire = await origin.get(cid);
    assert.deepEqual(js.decodeDrisl(wire), {
      type: "covalence.chunked-file.v1", size: data.length, sha256: hash,
      blocks: [first, first, last].map((id) => ({ "/": id })),
    });
    host.map.clear();
    assert.equal(await origin.getFile(cid), null);
    const result = await cas.getFile(cid);
    assert.equal(result.size, data.length);
    assert.deepEqual(concat(await readAll(result.body)), data);
    const limits = { maxBlocks: 3, maxBytes: wire.length + 4 };
    assert.deepEqual(await readAll(cas.walkBlocks([cid, cid], limits)), [
      { cid, bytes: wire }, { cid: first, bytes: text("abc") }, { cid: last, bytes: text("X") },
    ]);
    for (const smaller of [{ maxBlocks: 2 }, { maxBytes: wire.length }]) {
      await assert.rejects(readAll(cas.walkBlocks([cid], { ...limits, ...smaller })), coded("invalid"));
    }
  } finally {
    cas.free();
    origin.free();
  }
});

test("streams reject bad claims, missing blocks and bad digests", async () => {
  const cas = new js.Cas(new MemoryHost());
  try {
    const empty = await cas.putFile(source([]), { size: 0, sha256: sha256(text("")) });
    assert.deepEqual(await readAll((await cas.getFile(empty)).body), []);
    const options = { size: 1, sha256: sha256(text("x")) };
    for (const bytes of ["", "y", "xy"]) {
      await assert.rejects(cas.putFile(source([text(bytes)]), options), coded("integrity"));
    }
    const failure = new Error("input stopped");
    await assert.rejects(cas.putFile(source([failure]), options), coded("io", failure));
    const a = await cas.put(text("a"));
    for (const [second, code] of [[a, "integrity"], [js.blake3Cid(text("z")), "store"]]) {
      const root = await putRecord(cas, {
        type: "covalence.chunked-file.v1", size: 2, sha256: sha256(text("ab")),
        blocks: [{ "/": a }, { "/": second }],
      });
      const reader = (await cas.getFile(root)).body.getReader();
      assert.deepEqual((await reader.read()).value, text("a"));
      await assert.rejects(reader.read(), coded(code));
    }
  } finally {
    cas.free();
  }
});
