import assert from "node:assert/strict";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";

import { js, coded } from "./support.mjs";

test("cache weighs byte views, retains object identity, and refreshes hits", (t) => {
  const cache = new js.MemoryLruCache(3);
  t.after(() => cache.free());
  const view = new DataView(new ArrayBuffer(8), 1, 2);
  cache.set("view", view);
  cache.set("older", {});
  assert.equal(cache.get("view"), view);
  cache.set("empty", new Uint8Array());
  assert.equal(cache.get("older", null), null);
  const stats = cache.stats();
  assert.ok(Object.isFrozen(stats));
  assert.deepEqual(stats, {
    hits: 1, misses: 1, evictions: 1,
    entries: 2, weight: 3, budget: 3,
  });
  cache.set("view", view, { cost: 4 });
  assert.equal(cache.has("view"), false);
  assert.equal(cache.has("empty"), true);
  cache.set("override", new Uint8Array(8), { cost: 1 });
  assert.equal(cache.size, 2);
  assert.equal(cache.delete("empty"), true);
  assert.equal(cache.delete("empty"), false);
  cache.clear();
  assert.equal(cache.size, 0);
});

test("a cache loader runs only on miss and may reenter or throw", (t) => {
  const cache = new js.MemoryLruCache(3);
  t.after(() => cache.free());
  const err = new Error("loader failed");
  const fail = () => { throw err; };
  assert.throws(() => cache.getOrSet("a", fail), (e) => e === err);
  assert.equal(cache.has("a"), false);
  const first = cache.getOrSet("a", () => {
    cache.set("b", null);
    return new Uint8Array(2);
  });
  assert.equal(cache.getOrSet("a", fail), first);
  assert.equal(cache.pop("b", "absent"), null);
  assert.equal(cache.pop("b", "absent"), "absent");
  cache.set("b", undefined);
  assert.equal(cache.getOrSet("b", fail), undefined);
  assert.equal(cache.has("b"), true);
});

test("cache expiry and input checks", async (t) => {
  const cache = new js.MemoryLruCache(2, 0.01);
  t.after(() => cache.free());
  cache.set("expire", 2);
  cache.getOrSet("keep", () => 1, { ttl: 60 });
  await delay(40);
  assert.equal(cache.get("expire"), undefined);
  assert.equal(cache.stats().weight, 1);
  for (const options of [{ cost: -1 }, { cost: 1.5 }, { ttl: NaN }, { ttl: -1 }]) {
    assert.throws(() => cache.set("keep", 3, options), coded("invalid"));
  }
  assert.equal(cache.get("keep"), 1);
  assert.throws(() => new js.MemoryLruCache(2 ** 32), coded("invalid"));
  assert.throws(() => new js.MemoryLruCache(1, Infinity), coded("invalid"));
});
