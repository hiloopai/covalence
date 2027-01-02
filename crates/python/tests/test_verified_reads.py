"""Verified batch responses and chunk streams across the Python provider boundary."""

import asyncio
from hashlib import sha256

import pytest
from covalence import Cas, Cid, DeniedError, IntegrityError, StoreError
from covalence.cas import AsyncCas, VerifiedCas, read_many, verify_blocks
from covalence.files import ChunkedFile


class Source:
    def __init__(self, blocks: list[bytes | None]) -> None:
        self.blocks = blocks
        self.calls: list[Cid] = []

    def put(self, data: bytes) -> Cid:
        raise AssertionError("unexpected write")

    def get(self, cid: Cid) -> bytes | None:
        self.calls.append(cid)
        return self.blocks.pop(0)


class Batch(Source):
    def get_many(self, keys: list[Cid], *, max_bytes: int) -> list[bytes | None]:
        self.calls.extend(keys)
        return self.blocks


def test_mixed_responses_preserve_slots_and_hide_bad_bytes() -> None:
    a, b = Cid.of(b"a"), Cid.of(b"b", "sha256", "drisl")
    keys = [a, b, a, b, Cid.of(b"")]
    blocks = [b"a", None, b"bad", b"b", b""]
    results = verify_blocks(keys, blocks, max_bytes=5)
    assert [r.cid for r in results] == keys
    assert [r.status for r in results] == ["verified", "missing", "corrupt", "verified", "verified"]
    assert [r.data for r in results] == [b"a", None, None, b"b", b""]
    assert verify_blocks([], [], max_bytes=0) == []


def test_read_many_fetches_distinct_keys_and_restores_all_positions() -> None:
    a, b, c = Cid.of(b"a"), Cid.of(b"b"), Cid.of(b"c", "sha256")
    keys = [c, b, c, a, b, a]
    blocks = [b"c", None, b"bad"]
    singles, batch, threaded = Source(blocks.copy()), Batch(blocks), Batch(blocks)
    for results in [
        read_many(singles, keys, max_bytes=8),
        read_many(batch, keys, max_bytes=8),
        asyncio.run(AsyncCas(threaded).read_many(keys, max_bytes=8)),
    ]:
        assert [r.cid for r in results] == keys
        assert [r.status for r in results] == [
            "verified",
            "missing",
            "verified",
            "corrupt",
            "missing",
            "corrupt",
        ]
        assert [r.data for r in results] == [b"c", None, b"c", None, None, None]
    assert read_many(batch, [], max_bytes=0) == []
    assert singles.calls == batch.calls == threaded.calls == [c, b, a]


@pytest.mark.parametrize("algorithm", ["blake3", "sha1", "sha256", "sha512", "sha3-256"])
def test_requested_hash_algorithm(algorithm: str) -> None:
    data = b"payload"
    key = Cid.of(data, algorithm, "drisl").to_raw()
    assert Cid.of(data, key.hash) == key
    for result in [
        verify_blocks([key], [data], max_bytes=7)[0],
        read_many(Batch([data]), [key], max_bytes=7)[0],
        read_many(Source([data]), [key], max_bytes=7)[0],
    ]:
        assert (result.cid, result.status, result.data) == (key, "verified", data)
    bad = verify_blocks([key], [b"changed"], max_bytes=7)[0]
    assert (bad.cid, bad.status, bad.data) == (key, "corrupt", None)


def test_no_retry_or_partial_results_on_provider_failure() -> None:
    class Denied(Source):
        def get_many(self, keys: list[Cid], *, max_bytes: int) -> list[bytes | None]:
            assert max_bytes == 3
            raise DeniedError("denied")

    source = Denied([b"a"])
    key = Cid.of(b"a")
    with pytest.raises(DeniedError):
        read_many(source, [key], max_bytes=3)
    assert not source.calls
    for wrong in [[], [None, None]]:
        with pytest.raises(IntegrityError):
            read_many(Batch(list(wrong)), [key], max_bytes=3)
        with pytest.raises(IntegrityError):
            verify_blocks([key], wrong, max_bytes=3)
    with pytest.raises(IntegrityError):
        read_many(VerifiedCas(Batch([b"x"])), [key], max_bytes=3)


def test_limit_includes_repeats_and_rejected_bytes() -> None:
    a = Cid.of(b"a")
    keys = [a, a, a, a]
    blocks = [b"a", b"a", b"xx", None]
    with pytest.raises(OverflowError):
        verify_blocks(keys, blocks, max_bytes=3)
    with pytest.raises(OverflowError):
        read_many(Batch([b"x"]), keys, max_bytes=3)
    source = Source([b"a"])
    with pytest.raises(OverflowError):
        read_many(source, keys, max_bytes=3)
    assert source.calls == [a]
    with pytest.raises(ValueError):
        read_many(source, keys, max_bytes=-1)


def test_async_chunks_verify_the_full_stream_and_stop_on_failure() -> None:
    store = Cas.memory()
    a, b = store.put(b"a"), store.put(b"b")
    digest = sha256(b"aba").digest()
    file = ChunkedFile(3, digest, (a, b, a)).with_block_size(1)

    async def check() -> None:
        client = AsyncCas(store)
        assert [x async for x in client.read_chunks(file, window=3)] == [b"a", b"b", b"a"]
        with pytest.raises(ValueError):
            await anext(client.read_chunks(file, window=0))
        with pytest.raises(IntegrityError):
            await anext(client.read_chunks(ChunkedFile(0, digest, ())))
        wrong = ChunkedFile(3, bytes(32), (a, b, a))
        chunks = client.read_chunks(wrong)
        assert await anext(chunks) == b"a"
        assert await anext(chunks) == b"b"
        with pytest.raises(IntegrityError):
            await anext(chunks)
        with pytest.raises(StopAsyncIteration):
            await anext(chunks)
        for block, error in [(None, StoreError), (b"x", IntegrityError)]:
            source = Source([b"a", block, b"a"])
            with pytest.raises(error):
                await anext(AsyncCas(source).read_chunks(file, window=2))
            assert source.calls == [a, b]

    asyncio.run(check())


def test_grouped_reads_cross_payloads_and_preserve_singleton_hashes() -> None:
    a = Cid.of(b"a", "sha256", "drisl")
    b = Cid.of(b"b")
    c = Cid.of(b"", "sha512")
    raw = a.to_raw()
    data = {raw: b"a", b: b"b", c: b""}
    calls: list[list[Cid]] = []

    class Provider(Source):
        def get_many(self, keys: list[Cid], *, max_bytes: int) -> list[bytes | None]:
            calls.append(keys)
            return [data[key] for key in keys]

    async def check() -> None:
        client = AsyncCas(Provider([]))
        groups = [(a,), (b, raw, b, a), (), (c,)]
        stream = client.read_chunks(iter(groups), prefetch=3)
        assert await anext(stream) == (raw, b"a")
        assert calls == [[raw, b]]
        assert [item async for item in stream] == [
            (Cid.of(b"baba"), b"baba"),
            (Cid.of(b""), b""),
            (c, b""),
        ]
        assert [key for batch in calls for key in batch] == [raw, b, b, raw, c]
        calls.clear()
        assert [item async for item in client.read_chunks([()] * 2)] == [(Cid.of(b""), b"")] * 2
        assert calls == []
        with pytest.raises(ValueError):
            await anext(client.read_chunks(groups, prefetch=0))

    asyncio.run(check())


def test_grouped_reads_stop_before_a_missing_or_corrupt_payload() -> None:
    a, b = Cid.of(b"a"), Cid.of(b"b", "sha256")

    async def check() -> None:
        for block, error in [(None, StoreError), (b"x", IntegrityError)]:
            source = Batch([b"a", block])
            stream = AsyncCas(source).read_chunks([(a,), (a, b), (a,)])
            assert await anext(stream) == (a, b"a")
            assert source.calls == [a, b]
            with pytest.raises(error, match=str(b)):
                await anext(stream)
            with pytest.raises(StopAsyncIteration):
                await anext(stream)

    asyncio.run(check())
