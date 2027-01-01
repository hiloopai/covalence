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
    source = Batch(blocks)
    for results in [
        verify_blocks(keys, blocks, max_bytes=5),
        read_many(source, keys, max_bytes=5),
        read_many(Source(blocks.copy()), keys, max_bytes=5),
        asyncio.run(AsyncCas(source).read_many(keys, max_bytes=5)),
    ]:
        assert [r.cid for r in results] == keys
        assert [r.status for r in results] == [
            "verified",
            "missing",
            "corrupt",
            "verified",
            "verified",
        ]
        assert [r.data for r in results] == [b"a", None, None, b"b", b""]
    assert source.calls == keys * 2
    assert read_many(source, [], max_bytes=0) == []
    assert verify_blocks([], [], max_bytes=0) == []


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
        read_many(Batch(blocks), keys, max_bytes=3)
    source = Source(blocks)
    with pytest.raises(OverflowError):
        read_many(source, keys, max_bytes=3)
    assert source.calls == keys[:3]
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
