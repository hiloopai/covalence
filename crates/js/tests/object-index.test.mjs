import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import test from "node:test";
import {
  BLAKE3, RAW, SHA2_256, cidOf, coded, concat, digestOf, js, MemoryHost, putRecord, readOnly, text,
} from "./support.mjs";

const {
  Cas, ObjectIndex, ProllyMap, decodeDrisl, encodeDrisl, inspectCasRecord,
  readGitRepoProjection, readSqliteGraph,
} = js;
const link = (cid) => ({ "/": cid });
const filled = (byte) => new Uint8Array(32).fill(byte);
const hex = (bytes) => Buffer.from(bytes).toString("hex");
const uint64 = (number) => {
  const bytes = new Uint8Array(8);
  new DataView(bytes.buffer).setBigUint64(0, BigInt(number));
  return bytes;
};

test("DRISL represents signed integers, links, bytes and own map properties", () => {
  const sha = link(cidOf(RAW, SHA2_256, filled(7)));
  const blake = link(cidOf(RAW, BLAKE3, filled(8)));
  const value = {
    nested: [null, false, true, -9007199254740991, 9007199254740991, 0, "ä🦉", sha],
    big: [-(1n << 63n), -9007199254740992n, 9007199254740992n, (1n << 63n) - 1n],
    bytes: Uint8Array.of(0, 255),
    ["__proto__"]: { constructor: 1 },
    slash: { "/": "no CID" },
  };
  const encoded = encodeDrisl(value);
  for (const profile of [undefined, "strict", "bdasl", "lenient"]) {
    assert.deepEqual(decodeDrisl(encoded, profile), value);
  }
  assert.equal(Object.getPrototypeOf(decodeDrisl(encoded)), Object.prototype);
  const cidText = text(sha["/"]);
  const literalMap = concat([Uint8Array.of(0xa1, 0x61, 0x2f, 0x78, cidText.length), cidText]);
  const decodedMap = decodeDrisl(literalMap);
  assert.deepEqual(decodedMap, sha);
  assert.deepEqual(encodeDrisl(decodedMap), literalMap);
  assert.notDeepEqual(encodeDrisl({ ...decodedMap }), literalMap);
  assert.deepEqual(decodeDrisl(encodeDrisl(blake), "bdasl"), blake);
  assert.deepEqual(decodeDrisl(encodeDrisl(blake), "lenient"), blake);
  assert.throws(() => decodeDrisl(encodeDrisl(blake), "strict"), coded("invalid"));
  assert.throws(() => decodeDrisl(encoded, "unknown"), coded("invalid"));
  assert.throws(() => decodeDrisl(Uint8Array.of(255)), coded("invalid"));
  for (const unsupported of [Infinity, NaN, 1.5, 2 ** 53, 1n << 63n, new Map(), undefined, "\ud800"]) {
    assert.throws(() => encodeDrisl(unsupported), coded("invalid"));
  }
  const cycle = [];
  cycle.push(cycle);
  assert.throws(() => encodeDrisl(cycle), coded("invalid"));
});

async function fixture(cas) {
  const object = filled(0xaf);
  const other = filled(0x24);
  const arena = filled(0x11);
  const content = await putRecord(cas, { title: "example" });
  const raw = await cas.put(text("raw object"));
  const objects = await ProllyMap.build(cas, [[object, link(content)], [other, link(raw)]]);
  const names = await ProllyMap.build(cas, [
    [concat([arena, Uint8Array.of(0)]), uint64(1)],
    [concat([arena, Uint8Array.of(1), uint64(1)]), object],
    [concat([arena, Uint8Array.of(2), object]), uint64(1)],
  ]);
  const relationValue = { $type: "example.relation", note: "follows" };
  const relation = await putRecord(cas, relationValue);
  const relations = await ProllyMap.build(cas, [[concat([object, other]), link(relation)]]);
  const roots = { objects: objects.root, names: names.root, relations: relations.root };
  const descriptor = { objects: link(roots.objects), names: link(roots.names) };
  const v1 = await putRecord(cas, { $type: "vc.cov.object-index.v1", ...descriptor });
  const v2 = await putRecord(cas, {
    $type: "vc.cov.object-index.v2", ...descriptor, relations: link(roots.relations),
  });
  for (const item of [objects, names, relations]) item.free();
  return {
    v1, v2, roots, object: hex(object), other: hex(other), arena: hex(arena),
    content, raw, relation, relationValue,
  };
}

test("v1 and v2 object indexes resolve checked object, arena and relation rows", async () => {
  const storage = new MemoryHost();
  const writer = new Cas(storage);
  const data = await fixture(writer);
  const reader = new Cas(readOnly(storage));
  const expected = { objectId: data.object, cid: data.content };
  for (const [version, root] of [[1, data.v1], [2, data.v2]]) {
    const index = await ObjectIndex.open(reader, root);
    assert.equal(index.root, root);
    const roots = { ...data.roots };
    if (version === 1) delete roots.relations;
    assert.deepEqual(await index.summary(), {
      root, profile: `vc.cov.object-index.v${version}`, objectCount: 2, relationCount: version - 1,
      arenaCount: 1, arenas: [data.arena], prollyRoots: roots,
    });
    assert.equal((await inspectCasRecord(reader, root)).kind, "object-index");
    assert.deepEqual(await index.resolveObject(data.object.toUpperCase()), expected);
    assert.equal(await index.resolveObject("ff".repeat(32)), null);
    await assert.rejects(index.resolveObject("ff"), coded("invalid"));
    assert.deepEqual(await index.listObjects(), [{ objectId: data.other, cid: data.raw }, expected]);
    assert.deepEqual(await index.listObjects({ prefixHex: "A", limit: 1 }), [expected]);
    assert.deepEqual(await index.listObjects({ prefixHex: "b" }), []);
    assert.deepEqual(await index.listObjects({ limit: 0 }), []);
    const local = { ...expected, arenaId: data.arena, localNumber: 1 };
    assert.deepEqual(await index.resolveLocal(data.arena, 1), local);
    assert.equal(await index.resolveLocal(data.arena, 2), null);
    await assert.rejects(index.resolveLocal(data.arena, 0), coded("invalid"));
    assert.deepEqual(await index.listArenas(), [{
      arenaId: data.arena, highWaterMark: 1, mappingCount: 1, mappings: [local],
    }]);
    assert.deepEqual(await index.listArenas({ limit: 0 }), []);
    assert.deepEqual(await index.listRelations({ subjectHex: data.other }), []);
    assert.deepEqual(await index.listRelations({ kind: "unknown" }), []);
    assert.deepEqual(await index.listRelations({ subjectHex: data.object, kind: "example.relation" }),
      version === 1 ? [] : [{
        subjectId: data.object, objectId: data.other, cid: data.relation,
        kind: "example.relation", value: data.relationValue,
      }]);
    index.free();
  }
  const empty = await ProllyMap.empty(writer);
  const bad = await putRecord(writer, {
    $type: "vc.cov.object-index.v2", objects: link(empty.root), names: link(empty.root),
    relations: link(empty.root),
  });
  await assert.rejects(ObjectIndex.open(reader, bad), coded("invalid"));
  const brokenNames = await ProllyMap.build(writer, [
    [concat([filled(0x11), Uint8Array.of(0)]), uint64(1)],
    [concat([filled(0x11), Uint8Array.of(1), uint64(1)]), filled(0xaf)],
  ]);
  const broken = await putRecord(writer, {
    $type: "vc.cov.object-index.v1", objects: link(data.roots.objects), names: link(brokenNames.root),
  });
  const brokenIndex = await ObjectIndex.open(reader, broken);
  await assert.rejects(brokenIndex.resolveLocal(data.arena, 1), coded("invalid"));
  await assert.rejects(brokenIndex.listArenas(), coded("invalid"));
});

test("assembly inspection exposes fields, links and validated claims", async () => {
  const storage = new MemoryHost();
  const writer = new Cas(storage);
  const { v1, content } = await fixture(writer);
  const assembly = await putRecord(writer, {
    $type: "example.assembly.v1", title: "Case", roles: [[text("name"), link(content)]],
  });
  const claimValue = {
    $type: "vc.cov.assembly.claim.v1", assembly_root: link(assembly),
    profile_version: "example.assembly.v1", rule_id: "example.rule", rule_version: "1",
    context_cut: link(v1), conclusion: true, evidence: [link(content)], child_claims: [],
  };
  const cid = await putRecord(writer, claimValue);
  const reader = new Cas(readOnly(storage));
  const index = await ObjectIndex.open(reader, v1);
  assert.deepEqual(await index.inspectAssembly(assembly), {
    cid: assembly, profile: "example.assembly.v1", typeTag: "example.assembly.v1",
    metadata: { title: "Case" }, roles: { roles: [content] }, links: [content],
  });
  const record = await inspectCasRecord(reader, cid);
  assert.equal(record.kind, "assembly-claim");
  assert.equal(record.decodeProfile, "bdasl");
  assert.deepEqual(record.value, claimValue);
  assert.deepEqual(new Set(record.links), new Set([assembly, v1, content]));
  assert.deepEqual(record.claim, {
    assemblyRoot: assembly, profileVersion: "example.assembly.v1", ruleId: "example.rule",
    ruleVersion: "1", contextCut: v1, conclusion: true, evidence: [content], childClaims: [],
  });
  assert.deepEqual((await index.inspectAssembly(cid)).claim, record.claim);
  const malformed = await putRecord(writer, { ...claimValue, context_cut: "not a link" });
  await assert.rejects(index.inspectAssembly(malformed), coded("invalid"));
  await assert.rejects(inspectCasRecord(reader, malformed), coded("invalid"));
});

const gitId = (format, bytes) =>
  Uint8Array.of(1, 0x78, format === "sha1" ? 0x11 : 0x12,
    format === "sha1" ? 20 : 32, ...createHash(format).update(bytes).digest());

async function gitObject(cas, format, kind, body) {
  const raw = concat([text(`${kind} ${body.length}\0`), body]);
  return { id: gitId(format, raw), raw, cid: await cas.put(raw), kind, size: body.length };
}

async function page(cas, rows) {
  if (rows.length <= 256) return putRecord(cas, rows);
  const children = [];
  for (let i = 0; i < rows.length; i += 256) {
    children.push(link(await page(cas, rows.slice(i, i + 256))));
  }
  return putRecord(cas, children);
}

test("Git repository projections read pages and resolve raw SHA-1 and SHA-256 objects", async () => {
  const writer = new Cas(new MemoryHost());
  for (const [format, count] of [["sha1", 1], ["sha256", 520]]) {
    const blob = await gitObject(writer, format, "blob", text("hello\n"));
    const tree = await gitObject(writer, format, "tree",
      concat([text("100644 hello.txt\0"), blob.id.subarray(4)]));
    const commit = await gitObject(writer, format, "commit", text(
      `tree ${hex(tree.id.subarray(4))}\nauthor Example <example@example.com> 0 +0000\n` +
      "committer Example <example@example.com> 0 +0000\n\ninitial\n"));
    const head = "refs/heads/0000";
    const refs = Array.from({ length: count }, (_, n) =>
      [`refs/heads/${String(n).padStart(4, "0")}`, commit.id]);
    const objects = [blob, tree, commit];
    for (let n = 3; n < count; n++) {
      objects.push(await gitObject(writer, format, "blob", text(`file ${n}`)));
    }
    objects.sort((a, b) => Buffer.compare(a.id, b.id));
    const refPages = await page(writer, refs);
    const refsCid = count > 256 ? await putRecord(writer, [link(refPages)]) : refPages;
    const objectsCid = await page(writer, objects.map(({ id, kind, size, cid }) =>
      [id, [kind, size, link(cid)]]));
    const root = await putRecord(writer, {
      $type: "vc.cov.git.repo.v1", format, head, refs: link(refsCid), objects: link(objectsCid),
    });
    const projection = await readGitRepoProjection(writer, root);
    assert.equal(projection.format, format);
    assert.equal(projection.head, head);
    assert.equal(projection.root, root);
    assert.equal(projection.refsCid, refsCid);
    assert.equal(projection.objectsCid, objectsCid);
    assert.equal(projection.refs.length, count);
    assert.equal(projection.objects.length, objects.length);
    assert.equal(projection.truncatedRefs, false);
    assert.deepEqual(projection.refs[0], {
      name: head, oid: hex(commit.id.subarray(4)), gitCid: js.formatCid(commit.id),
    });
    for (const expected of [blob, tree, commit]) {
      const row = projection.objects.find((row) => row.oid === hex(expected.id.subarray(4)));
      assert.deepEqual(row, {
        oid: hex(expected.id.subarray(4)), gitCid: js.formatCid(expected.id),
        kind: expected.kind, size: expected.size, rawCid: expected.cid,
      });
      assert.deepEqual(await writer.get(row.rawCid), expected.raw);
    }
    const limited = await readGitRepoProjection(writer, root, { maxRefs: 0, maxObjects: 2 });
    assert.deepEqual(limited.refs, []);
    assert.deepEqual(limited.objects, projection.objects.slice(0, 2));
    assert.equal(limited.truncatedRefs, true);
    assert.equal(limited.truncatedObjects, true);
    assert.equal((await inspectCasRecord(writer, root)).kind, "git-repo");
  }
  const empty = await putRecord(writer, []);
  const invalid = await putRecord(writer, [["refs/heads/main", Uint8Array.of(1)]]);
  const malformed = await putRecord(writer, {
    $type: "vc.cov.git.repo.v1", format: "sha1", head: "", refs: link(invalid), objects: link(empty),
  });
  await assert.rejects(readGitRepoProjection(writer, malformed), coded("invalid"));
  const root = await putRecord(writer, {
    $type: "vc.cov.git.repo.v1", format: "sha1", head: "", refs: link(empty), objects: link(empty),
  });
  const result = await readGitRepoProjection(writer, root, { maxRefs: 0, maxObjects: 0 });
  assert.equal(result.truncatedRefs, false);
  assert.equal(result.truncatedObjects, false);
});

test("SQLite callgraph and taskgraph records expose the linked Prolly entries", async () => {
  const storage = new MemoryHost();
  const writer = new Cas(storage);
  const tree = await putRecord(writer, { title: "tree" });
  const assembly = await putRecord(writer, { $type: "example.assembly.v1" });
  const sqlite = await writer.put(text("SQLite format 3\0"));
  const rows = Array.from({ length: 270 }, (_, n) => [Uint8Array.of(n >> 8, n & 255), { n }]);
  const map = await ProllyMap.build(writer, rows);
  const callgraph = await putRecord(writer, {
    $type: "vc.cov.sqlite.callgraph.v1", tree: link(tree), assembly: link(assembly),
    sqlite: link(sqlite), functions: link(map.root),
  });
  const taskgraph = await putRecord(writer, {
    $type: "vc.cov.sqlite.taskgraph.v1", tree: link(tree), assembly: link(assembly),
    callgraph: link(callgraph), tasks: link(map.root),
  });
  const reader = new Cas(readOnly(storage));
  for (const [root, kind, fields] of [
    [callgraph, "sqlite-callgraph", { sqliteCid: sqlite, functionsCid: map.root }],
    [taskgraph, "sqlite-taskgraph", { callgraphCid: callgraph, tasksCid: map.root }],
  ]) {
    const record = await inspectCasRecord(reader, root);
    assert.equal(record.kind, kind);
    assert.equal(record.treeCid, tree);
    assert.equal(record.assemblyCid, assembly);
    const graph = await readSqliteGraph(reader, root);
    assert.equal(graph.root, root);
    assert.equal(graph.kind, kind);
    assert.equal(graph.entryCount, rows.length);
    assert.equal(graph.entries.length, 256);
    assert.equal(graph.truncated, true);
    assert.deepEqual(graph.entries[255], { key: rows[255][0], value: { n: 255 } });
    assert.deepEqual(graph.links, record.links);
    for (const [field, value] of Object.entries(fields)) {
      assert.equal(graph[field], value);
      assert.equal(record[field], value);
    }
    assert.deepEqual((await readSqliteGraph(reader, root, { limit: 0 })).entries, []);
    assert.equal((await readSqliteGraph(reader, root, { limit: 500 })).truncated, false);
  }
  const node = await map.inspectNode();
  assert.equal((await inspectCasRecord(reader, map.root)).kind, `prolly-${node.kind}`);
  const malformed = await putRecord(writer, { $type: "vc.cov.sqlite.taskgraph.v1", tree: link(tree) });
  await assert.rejects(readSqliteGraph(reader, malformed), coded("invalid"));
  await assert.rejects(inspectCasRecord(reader, malformed), coded("invalid"));
});

test("record inspection distinguishes raw and generic DRISL and rejects corrupt blocks", async () => {
  const storage = new MemoryHost();
  const writer = new Cas(storage);
  const bytes = Uint8Array.of(255, 255);
  const cid = await writer.put(bytes);
  const host = readOnly(storage);
  const reader = new Cas(host);
  assert.deepEqual(await inspectCasRecord(reader, cid), {
    cid, byteLength: 2, typeTag: null, links: [], kind: "raw",
  });
  const key = host.reads[0];
  storage.map.set(key, Uint8Array.of(255, 254));
  await assert.rejects(inspectCasRecord(reader, cid), coded("integrity"));
  storage.map.delete(key);
  await assert.rejects(inspectCasRecord(reader, cid), coded("store"));
  const value = [null, { $type: "nested", nested: [link(cid), link(cid)] }];
  const record = await inspectCasRecord(reader, await putRecord(writer, value));
  assert.equal(record.kind, "drisl");
  assert.equal(record.typeTag, null);
  assert.deepEqual(record.value, value);
  assert.deepEqual(record.links, [cid, cid]);
  const invalidNode = await putRecord(writer, { $type: "vc.cov.prolly.leaf", entries: 1 });
  await assert.rejects(inspectCasRecord(reader, invalidNode), coded("invalid"));
  assert.equal(digestOf(cid).length, 32);
});

test("reads the Rust formalizer's emitted graph records, index and claim", {
  skip: !process.env.COVALENCE_FORMALIZE_FIXTURE,
}, async () => {
  const directory = process.env.COVALENCE_FORMALIZE_FIXTURE;
  const [call, task, index, claim] = (await readFile(join(directory, "roots"), "utf8")).split("\n");
  const host = readOnly(new MemoryHost());
  host.get = async (key) => {
    const match = /^blake3\/([a-z2-7]{52})\/bytes$/.exec(key);
    assert.ok(match, key);
    return new Uint8Array(await readFile(join(directory, match[1])));
  };
  const reader = new Cas(host);
  const callgraph = await readSqliteGraph(reader, call);
  const taskgraph = await readSqliteGraph(reader, task);
  const assembly = await inspectCasRecord(reader, claim);
  assert.equal(assembly.kind, "assembly-claim");
  assert.equal(callgraph.kind, "sqlite-callgraph");
  assert.equal(callgraph.treeCid, assembly.claim.contextCut);
  assert.equal(callgraph.assemblyCid, assembly.claim.assemblyRoot);
  assert.ok(js.parseCid(callgraph.sqliteCid));
  assert.ok(js.parseCid(callgraph.functionsCid));
  assert.equal(callgraph.entryCount, 260);
  assert.equal(taskgraph.kind, "sqlite-taskgraph");
  assert.equal(taskgraph.treeCid, callgraph.treeCid);
  assert.equal(taskgraph.assemblyCid, callgraph.assemblyCid);
  assert.equal(taskgraph.callgraphCid, call);
  assert.ok(js.parseCid(taskgraph.tasksCid));
  assert.equal(taskgraph.entryCount, 260);
  assert.ok(await ObjectIndex.open(reader, index));
  assert.deepEqual(assembly.claim.evidence.slice(0, 2), [call, task]);
});
