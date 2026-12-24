import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import test from "node:test";
import { MemoryHost, coded, concat, js, putRecord, readAll, readOnly, source, text } from "./support.mjs";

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
    const fixed = await cas.putFile(source([data]), {
      size: data.length, sha256: hash, blockSize: 3, recordBlockSize: true,
    });
    assert.equal(fixed, "bafyr4ifjhfafuddoqnqhunmjb2juahb4uv43saj55xkafcomaqvmsq5pji");
    const first = js.blake3Cid(text("abc"));
    const last = js.blake3Cid(text("X"));
    const wire = await origin.get(cid);
    assert.deepEqual(js.decodeDrisl(wire), {
      type: "covalence.chunked-file.v1", size: data.length, sha256: hash,
      blocks: [first, first, last].map((id) => ({ "/": id })),
    });
    host.map.clear();
    assert.equal(await origin.getFile(cid), null);
    assert.equal(await origin.getFileRange(cid, 0, 1), null);
    assert.deepEqual(await cas.getFileRange(cid, 2, 7), data.slice(2));
    const indexed = await cas.getFile(fixed);
    assert.equal(indexed.blockSize, 3);
    assert.deepEqual(concat(await readAll(indexed.body)), data);
    assert.deepEqual(await cas.getFileRange(fixed, 1, 7), data.slice(1));
    const result = await cas.getFile(cid);
    assert.equal(result.size, data.length);
    assert.equal(result.blockSize, null);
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

test("cold ranges read the manifest and only the intersecting payload blocks", async () => {
  const host = new MemoryHost();
  const writer = new js.Cas(host);
  const view = readOnly(host);
  const reader = new js.Cas(view);
  let active = 0, peak = 0;
  const get = view.get;
  view.get = async (key) => {
    peak = Math.max(peak, ++active);
    const result = await get(key);
    active--;
    return result;
  };
  try {
    const size = 64 << 10;
    const blocks = Array.from({ length: 32 }, (_, i) => new Uint8Array(size).fill(i));
    const data = concat(blocks);
    const cid = await writer.putFile(source(blocks), {
      size: data.length, sha256: sha256(data), blockSize: size, recordBlockSize: true,
    });
    const start = 16 * size;
    for (const [offset, count, payloads] of [[0, 0, 0], [0, size, 1], [1, size, 2]]) {
      view.reads.length = 0;
      const from = start + offset;
      assert.deepEqual(await reader.getFileRange(cid, from, from + count), data.slice(from, from + count));
      assert.equal(view.reads.length, 1 + payloads);
    }
    assert.equal(peak, 2);
    for (const [a, b] of [[true, 1], [-1, 1], [1.5, 2], [2, 1], [0, data.length + 1]]) {
      await assert.rejects(reader.getFileRange(cid, a, b), coded("invalid"));
    }
    // Corruption outside the requested slice still invalidates the block.
    host.map.get(view.reads[1])[size - 1] ^= 1;
    await assert.rejects(reader.getFileRange(cid, start, start + 1), coded("integrity"));
  } finally {
    reader.free();
    writer.free();
  }
});

test("fixed layouts reject CID-valid blocks of the wrong length", async () => {
  const cas = new js.Cas(new MemoryHost());
  try {
    const blocks = await Promise.all(["a", "bc"].map(async (s) => ({ "/": await cas.put(text(s)) })));
    const root = await putRecord(cas, {
      type: "covalence.chunked-file.v2", size: 3, sha256: sha256(text("abc")), blocks, block_size: 2,
    });
    await assert.rejects(cas.getFileRange(root, 0, 1), coded("integrity"));
    await assert.rejects(cas.getFileRange(root, 2, 3), coded("integrity"));
    await assert.rejects(readAll((await cas.getFile(root)).body), coded("integrity"));
  } finally {
    cas.free();
  }
});

test("file offsets above 32 bits do not wrap on wasm32", async () => {
  const cas = new js.Cas(new MemoryHost());
  try {
    const start = 2 ** 32;
    const blocks = Array(1024).fill({ "/": js.blake3Cid(text("absent")) });
    blocks.push({ "/": await cas.put(text("tail")) });
    const root = await putRecord(cas, {
      type: "covalence.chunked-file.v2", block_size: 4 << 20, size: start + 4,
      sha256: new Uint8Array(32), blocks,
    });
    assert.deepEqual(await cas.getFileRange(root, start + 1, start + 4), text("ail"));
  } finally {
    cas.free();
  }
});
