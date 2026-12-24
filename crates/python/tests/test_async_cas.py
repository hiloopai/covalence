"""`AsyncCas` keeps the event loop free, bounds its threads and checks every read."""

import asyncio
import gc
import threading
import time
from collections.abc import Awaitable, Callable
from contextvars import ContextVar
from io import BytesIO

import pytest
from covalence import Cas, Cid, DeniedError, IntegrityError, SchemaError
from covalence.cache import MemoryLruCache
from covalence.cas import AsyncCas, CachedCas, CasClient, VerifiedCas, put_typed
from covalence.files import ChunkedFile


class Slow:
    """A client whose reads wait until the test lets them go."""

    def __init__(self) -> None:
        self.go = threading.Event()
        self.lock = threading.Lock()
        self.started: list[Cid] = []
        self.running = self.most = 0

    def put(self, data: bytes) -> Cid:
        return Cid.of(data)

    def get(self, cid: Cid) -> bytes | None:
        with self.lock:
            self.started.append(cid)
            self.running += 1
            self.most = max(self.most, self.running)
        assert self.go.wait(30)
        with self.lock:
            self.running -= 1
        return None


async def until(condition: Callable[[], bool]) -> None:
    async with asyncio.timeout(30):
        while not condition():
            await asyncio.sleep(0.001)


def cids(count: int) -> list[Cid]:
    return [Cid.of(bytes([n])) for n in range(count)]


@pytest.mark.parametrize(
    "wrap",
    [
        lambda store: store,
        VerifiedCas,
        lambda store: CachedCas(Cas.memory(), store),
        lambda store: CachedCas(MemoryLruCache(1 << 20), store),
    ],
    ids=["store", "verified", "cached", "lru"],
)
def test_reads_match_the_blocking_client(wrap: Callable[[Cas], CasClient]) -> None:
    store = Cas.sqlite()
    blocks = [bytes([n]) * 1000 for n in range(50)]
    keys = store.put_many(blocks)
    record = ChunkedFile.store(
        store, BytesIO(b"hello"), size=5, sha256=Cid.of(b"hello", "sha256").digest, block_size=2
    )
    root = put_typed(store, record)
    absent = Cid.of(b"absent")
    cas = AsyncCas(wrap(store))

    async def read() -> None:
        assert await asyncio.gather(*map(cas.get, keys)) == blocks
        assert await cas.get(absent) is None
        assert await cas.get_many([keys[1], absent, keys[0]], max_bytes=2000) == [
            blocks[1],
            None,
            blocks[0],
        ]
        assert await cas.get_typed(root, ChunkedFile) == record
        for file in (record, record.with_block_size(2)):
            assert await cas.read_range(file, 1, 5) == b"ello"
            with pytest.raises(ValueError):
                await cas.read_range(file, 0, 6)
        assert await cas.get_typed(Cid.of(b"absent", codec="drisl"), ChunkedFile) is None
        with pytest.raises(OverflowError):
            await cas.get_many(keys, max_bytes=1)

    # One object serves one loop after another.
    asyncio.run(read())
    asyncio.run(read())


def test_errors_and_unverified_clients() -> None:
    class Bad(Slow):
        def get(self, cid: Cid) -> bytes | None:
            if cid == Cid.of(b"denied"):
                raise DeniedError("no access")
            return b"corrupt"

    store = Cas.memory()
    other = store.put_value({"other": 1}, profile="bdasl")

    async def read() -> None:
        cas = AsyncCas(Bad())
        with pytest.raises(DeniedError, match="no access"):
            await cas.get(Cid.of(b"denied"))
        reads: list[Awaitable[object]] = [
            cas.get(Cid.of(b"x")),
            cas.get_many([Cid.of(b"x")], max_bytes=100),
            cas.get_typed(Cid.of(b"x", codec="drisl"), ChunkedFile),
        ]
        for result in reads:
            with pytest.raises(IntegrityError):
                await result
        with pytest.raises(SchemaError):
            await AsyncCas(store).get_typed(other, ChunkedFile)

    asyncio.run(read())
    with pytest.raises(ValueError):
        AsyncCas(store, max_concurrency=0)


def test_the_loop_stays_free_and_abandoned_reads_count() -> None:
    client = Slow()
    first, second, dropped, last = cids(4)

    async def scenario() -> None:
        cas = AsyncCas(client, max_concurrency=2)
        # The loop runs this timeout while both threads block.
        reads = [asyncio.create_task(cas.get(cid)) for cid in (first, second)]
        await until(lambda: len(client.started) == 2)
        for read in reads:
            read.cancel()
        assert all(
            isinstance(error, asyncio.CancelledError)
            for error in await asyncio.gather(*reads, return_exceptions=True)
        )
        # Both reads still hold their places, so this one waits and is dropped.
        with pytest.raises(TimeoutError):
            async with asyncio.timeout(0.05):
                await cas.get(dropped)
        waiting = asyncio.create_task(cas.get(last))
        await asyncio.sleep(0.05)
        assert client.started == [first, second] or client.started == [second, first]
        client.go.set()
        assert await waiting is None

    asyncio.run(scenario())
    assert client.started[2:] == [last]
    assert client.most == 2


def test_run_sees_the_callers_context_and_takes_a_place() -> None:
    request: ContextVar[str] = ContextVar("request", default="none")
    store = Cas.memory()

    def work(suffix: str, *, times: int) -> tuple[str, bool]:
        return (request.get() + suffix) * times, threading.current_thread().name.startswith(
            "covalence-cas"
        )

    async def scenario() -> None:
        cas = AsyncCas(store)
        request.set("a")
        assert await cas.run(work, "b", times=2) == ("abab", True)
        assert await cas.get(await cas.run(store.put, b"new")) == b"new"

    asyncio.run(scenario())


def test_threads_end_with_the_object() -> None:
    def alive() -> int:
        return sum(t.name.startswith("covalence-cas") for t in threading.enumerate())

    gc.collect()
    cas = AsyncCas(Cas.memory())
    asyncio.run(cas.get(Cid.of(b"x")))
    assert alive() > 0
    del cas
    deadline = time.monotonic() + 30
    while alive() and time.monotonic() < deadline:
        gc.collect()
        time.sleep(0.01)
    assert alive() == 0
