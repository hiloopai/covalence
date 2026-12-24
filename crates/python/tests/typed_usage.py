"""Typed use of the public API, which `mypy --strict` checks in test_stubs.py."""

from collections.abc import Iterator
from io import BytesIO
from pathlib import Path
from typing import assert_type

from covalence import (
    Blob,
    BlobFact,
    Cas,
    ChunkManifest,
    Cid,
    Codec,
    DigestAccumulator,
    DigestResult,
    Error,
    Fact,
    Hash,
    IntegrityError,
    Kv,
    ProllyMap,
    SqliteConnection,
    SqliteCursor,
    SqliteDatabase,
    SqliteError,
    Value,
    config,
    digest_fileobj,
    instrument_telemetry,
    uninstrument_telemetry,
)
from covalence.cache import Cache, CacheStats, MemoryLruCache, NoopCache, cached
from covalence.cas import (
    AsyncCas,
    CachedCas,
    CasClient,
    DrislModel,
    VerifiedCas,
    decode_typed,
    export_snapshot,
    get_typed,
    import_snapshot,
    link,
    put_typed,
    walk_blocks,
)
from covalence.files import ChunkedFile
from covalence.oci import (
    Build,
    Builder,
    BuildKit,
    Builds,
    pin_image,
    store_recipe,
)
from covalence.refs import Head, MemoryRefs, Refs, S3Refs, SqliteRefs
from covalence.repo import LtHash, Repo, RepoOp, Snapshot, Write, check_format, next_tid
from covalence.sandbox import Gateway, Providers, SandboxProvider, SandboxSpec
from covalence.tasks import Event, Lifecycle, TaskRoot
from opentelemetry.trace import Tracer


def use_config(path: Path) -> None:
    assert_type(config.config_dir("example"), Path)
    assert_type(config.cache_dir("example", override_dir=path), Path)
    assert_type(config.data_dir("example"), Path)
    assert_type(config.state_dir("example"), Path)
    assert_type(config.runtime_dir("example"), Path)
    assert_type(config.parse("enabled = true")["enabled"] is True, bool)
    for value in config.read(path).values():
        if isinstance(value, str):
            assert_type(value, str)
    for value in config.read_required(str(path)).values():
        if isinstance(value, int):
            assert_type(value, int)


def use_cids() -> None:
    cid = Cid.of(b"hello", hash="sha2-256", codec=Codec("raw"))
    assert_type(cid, Cid)
    assert_type(Cid(str(cid)), Cid)
    assert_type(Cid(bytes(cid)), Cid)
    assert_type(cid.codec.name, str | None)
    assert_type(cid.hash, Hash)
    assert_type(cid.digest, bytes)
    assert_type(Hash.from_code(0x12).code, int)


def use_map(cas: Cas, event: Cid) -> None:
    index = ProllyMap(cas)
    before = assert_type(index.root, Cid)
    root = assert_type(index.put(b"k", Value(event)), Cid)
    assert_type(index.get(b"k"), Value | None)
    assert_type(index.range(end=b"z"), Iterator[tuple[bytes, Value]])
    assert_type(index.prefix(b"k"), Iterator[tuple[bytes, Value]])
    assert_type(index.diff(before, root), Iterator[tuple[bytes, Value | None, Value | None]])
    assert_type(index.apply([(b"a", None), (b"b", Value(None))]), Cid)
    assert_type(index.delete(b"k"), Cid)
    ProllyMap(cas, root).verify()


def use_values(cid: Cid) -> None:
    value = Value({"name": "a", "link": cid, "items": [1, b"x", None]})
    assert_type(value.kind == "map", bool)
    assert_type(Value.decode(value.encode()), Value)
    assert_type(value.links(), list[Cid])
    assert_type(value.cid(hash=Hash("sha256")), Cid)
    assert_type(value.cid("sha256"), Cid)
    native = value.to_native()
    if isinstance(native, dict) and isinstance(native["link"], Cid):
        assert_type(native["link"], Cid)


def use_digests() -> None:
    digest = DigestAccumulator("both", max_len=6)
    digest.update(b"abc")
    digest.update(bytearray(b"def"))
    finished = digest.finish()
    assert_type(finished, DigestResult)
    assert_type(hash(finished), int)
    result = digest_fileobj(BytesIO(b"abc"), algorithms="blake3", max_len=3)
    assert_type(finished == result, bool)
    assert_type(result.len, int)
    assert_type(result.sha256, bytes | None)
    assert_type(result.blake3, bytes | None)
    assert_type(result.raw_sha256, Cid | None)
    assert_type(result.raw_blake3, Cid | None)


def use_stores(path: str) -> None:
    cas = Cas.kv(Kv.memory(), prefix="blobs/")
    compressed = Cas.kv(Kv.memory(), compression="zstd", level=3)
    assert_type(compressed, Cas)
    assert_type(compressed.put(b"data"), Cid)
    assert_type(Cas.kv(Kv.memory(), compression="identity"), Cas)
    assert_type(Cas.kv(Kv.memory(), compression="deflate", level=0), Cas)
    assert_type(Cas.kv(Kv.memory(), compression="gzip"), Cas)
    assert_type(Cas.kv(Kv.memory(), compression="br"), Cas)
    cid = cas.put(bytearray(b"data"))
    assert_type(cas.get(cid), bytes | None)
    assert_type(cas.get_range(cid, 0, 2), bytes | None)
    assert_type(cas.missing([cid]), list[Cid])
    assert_type(Cas.sqlite(path).put_value([1, 2]), Cid)
    assert_type(Cas.sqlite_simple(path), Cas)
    assert_type(Cas.sqlite(path, read_only=True), Cas)
    assert_type(Cas.sqlite_simple(path, read_only=True), Cas)
    assert_type(Cas.fossil(path, read_only=True), Cas)
    assert_type(Cas.fossil(path), Cas)
    assert_type(Cas.fossil_repository(path).get(Cid.of(b"data", "sha3_256")), bytes | None)
    fact = cas.get_fact(cid)
    if fact is not None:
        assert_type(fact.value(), Value)
        checked: Fact = fact
        assert_type(checked.cid, Cid)


def use_blobs() -> None:
    blob = Blob(b"hello").slice(1, 3)
    assert_type(blob, Blob)
    assert_type(blob.read_all(), bytes)
    assert_type(blob.fact(Cid.of(b"ell")), BlobFact | None)


def handle_errors(cas: Cas, cid: Cid) -> bytes | None:
    try:
        return cas.get(cid)
    except IntegrityError as error:
        assert_type(error, IntegrityError)
        raise ValueError("corrupt") from error
    except Error:
        return None


def use_sqlite(cas: Cas, cid: Cid, path: Path, ids: list[int], names: dict[str, str]) -> None:
    manifest = ChunkManifest.of(b"data", chunk_size=4096, hash="sha2-256")
    assert_type(ChunkManifest.of_file(path, hash=Hash("blake3")), ChunkManifest)
    assert_type(ChunkManifest.load(cas, manifest.put(cas)), ChunkManifest | None)
    assert_type((manifest.size, manifest.chunk_size, manifest.chunks), tuple[int, int, int])
    assert_type(manifest.hash, Hash)
    assert_type(SqliteDatabase.open(cas, cid, verify=manifest, cache="file", cache_bytes=1 << 20, dir=path), SqliteDatabase | None)
    database = SqliteDatabase.open(cas, cid, verify="trusted-ranges", block_size=8192, fetch="aligned", fetch_bytes=1 << 20)
    if database is None:
        return
    assert_type(database.cid, Cid)
    assert_type(database.size, int)
    assert_type(database.stats()["fetches"], int)
    database.set_fetch("read-ahead")
    with database.connect() as connection:
        assert_type(connection, SqliteConnection)
        # Variables of narrower types are parameters too: sequences and mappings.
        cursor = connection.execute("SELECT ?, ?", ids)
        assert_type(cursor, SqliteCursor)
        assert_type(connection.execute("SELECT :a", names).fetchone(), tuple[None | int | float | str | bytes, ...] | None)
        assert_type(cursor.execute("SELECT ?", (b"x",)), SqliteCursor)
        assert_type(cursor.fetchmany(2), list[tuple[None | int | float | str | bytes, ...]])
        assert_type(cursor.fetchall(), list[tuple[None | int | float | str | bytes, ...]])
        if cursor.description is not None:
            assert_type(cursor.description[0][0], str)
        for row in connection.cursor().execute("SELECT 1"):
            if isinstance(row[0], int):
                assert_type(row[0], int)
        try:
            connection.execute("DELETE FROM t")
        except SqliteError as error:
            assert_type(error, SqliteError)
            checked: Error = error
            assert_type(checked, Error)
        cursor.close()


def use_cas_client(record: DrislModel, url: str, bearer: str) -> None:
    upstream = Cas.http(url, bearer=bearer, max_bytes=1024)
    assert_type(upstream, Cas)
    client: CasClient = CachedCas(Cas.memory(), VerifiedCas(upstream))
    assert_type(client.get(link(str(Cid.of(b"data")))), bytes | None)
    assert_type(link(Cid.of(b"data", "sha256"), profile="strict"), Cid)
    assert_type(client.put(b"data"), Cid)
    cid = put_typed(client, record, profile="strict")
    assert_type(cid, Cid)
    assert_type(get_typed(client, cid, type(record), profile="strict"), DrislModel | None)


def use_snapshots(cas: Cas, path: Path) -> None:
    root = import_snapshot(cas, path / "src", exclude={"tmp/cache"}, max_files=100)
    assert_type(root, Cid)
    export_snapshot(VerifiedCas(cas), root, str(path / "dst"), max_bytes=1 << 20)


def use_cache() -> None:
    cache = MemoryLruCache[str, bytes](1024, ttl=60)
    assert_type(cache.get("key", b""), bytes)
    assert_type(cache.get_or_set("key", lambda: b"data"), bytes)
    assert_type(cache.stats(), CacheStats)

    @cached(cache, key=str.lower, cost=len)
    def encode(text: str) -> bytes:
        return text.lower().encode()

    assert_type(encode("hello"), bytes)


def use_chunked_files(store: CasClient, budget: int) -> None:
    cache: Cache[Cid, bytes] = MemoryLruCache(budget) if budget else NoopCache[Cid, bytes]()
    client: CasClient = CachedCas(cache, store)
    digest = Cid.of(b"hello", "sha256").digest
    file = ChunkedFile.store(client, BytesIO(b"hello"), size=5, sha256=digest, block_size=2)
    assert_type(file.blocks, tuple[Cid, ...])
    assert_type(file.iter_bytes(client), Iterator[bytes])
    cid = put_typed(client, file)
    assert_type(get_typed(client, cid, ChunkedFile), ChunkedFile | None)
    encoded = cache.get(cid.to_raw())
    if encoded is not None:
        assert_type(decode_typed(cid, encoded, ChunkedFile), ChunkedFile)
    graph = walk_blocks(client, [cid], max_blocks=4, max_bytes=1024)
    assert_type(graph, Iterator[tuple[Cid, bytes]])


def use_tasks(store: CasClient, spec: Cid) -> None:
    root = TaskRoot(spec)
    assert_type(get_typed(store, put_typed(store, root), TaskRoot), TaskRoot | None)
    state = Lifecycle(root.cid())
    assert_type(state.admit("ready"), bool)
    state.apply(Event.requested(root.cid(), "ready"))


def use_sandboxes(gateway: Gateway, spec: SandboxSpec) -> None:
    provider = Providers({"hosted": gateway}).select("hosted")
    assert_type(provider, SandboxProvider)
    assert_type(Providers({"hosted": gateway}).supporting(spec), Providers)
    if provider.launch("run-1", spec).health != "up":
        assert_type(provider.stop("run-1"), None)
    status = gateway.status("run-1")
    down: bool = status.health in ("ended", "missing")
    assert_type(down, bool)
    assert_type(status.endpoints.get(8080), str | None)
    capabilities = provider.capabilities()
    assert_type(capabilities.missing(spec), frozenset[str])
    if capabilities.suspend is not None:
        assert_type(provider.suspend("run-1").health == "suspended", bool)


def use_refs(path: Path, root: Cid) -> None:
    stores: list[Refs] = [MemoryRefs(), SqliteRefs(path), S3Refs("s3://bucket/refs")]
    for refs in stores:
        head = refs.create("main", root)
        assert_type(head.root, Cid)
        moved = refs.compare_and_swap("main", head.version, root)
        assert_type(refs.get("main"), Head | None)
        assert_type(refs.list("ma", after="", limit=1), list[tuple[str, Head]])
        refs.delete("main", moved.version)


def use_repo(store: Cas) -> None:
    repo = Repo(store, MemoryRefs(), "amy", space="at:space/did:plc:org/a.b.c/d", repo="did:plc:amy")
    assert_type(repo.head(), Snapshot | None)
    write = Write.create("a.b.note", next_tid(), {"$type": "a.b.note", "tags": ["x"]})
    snapshot, ops = repo.apply([write], swap_commit=None)
    assert_type(ops, list[RepoOp])
    assert_type(snapshot.get("a.b.note", ops[0].rkey), Cid | None)
    assert_type(snapshot.read("a.b.note", ops[0].rkey), Value | None)
    assert_type(snapshot.list("a.b.note"), list[tuple[str, str, Cid]])
    assert_type(snapshot.state.add("a"), LtHash)
    assert_type(check_format("tid", snapshot.rev), str)
    assert_type(store.erase([snapshot.cid]), None)


async def use_async_cas(store: Cas, cid: Cid) -> None:
    blocks = AsyncCas(store, max_concurrency=2)
    assert_type(await blocks.get(cid), bytes | None)
    assert_type(await blocks.get_many([cid], max_bytes=1), list[bytes | None])
    assert_type(await blocks.get_typed(cid, TaskRoot), TaskRoot | None)
    assert_type(await blocks.run(store.put, b"block"), Cid)


def use_builds(store: CasClient, refs: Refs, context: Path) -> None:
    base = pin_image("alpine:3.22")
    recipe = store_recipe(
        store,
        f"FROM {base}\n",
        context,
        buildkit_version="v0.35.2",
        frontend=base.partition("@")[2],
        platform="linux/amd64",
        bases=[base],
    )
    builder: Builder = BuildKit("tcp://builder.example:1234", "ghcr.io/acme/app", timeout=60)
    builds = Builds(store, refs, "images/")
    assert_type(builds.find(recipe), Build | None)
    assert_type(builds.ensure(recipe, builder).image, str)


def use_telemetry(tracer: Tracer) -> None:
    instrument_telemetry()
    instrument_telemetry(tracer=tracer)
    assert_type(uninstrument_telemetry(), None)
