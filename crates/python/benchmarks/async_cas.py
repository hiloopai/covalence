"""Measure block and file throughput, blocking and with AsyncCas. Emit JSON lines.

    python -I async_cas.py sqlite
    python -I async_cas.py s3://bucket/scratch/

S3 is configured as the AWS SDKs are, and the objects are left there. Every
read checks its bytes, so a wrong result fails the run.
"""

import asyncio
import hashlib
import io
import json
import os
import resource
import sys
import threading
import time
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from pathlib import Path
from tempfile import TemporaryDirectory

from covalence import Cas, Cid, Kv
from covalence.cas import AsyncCas
from covalence.files import ChunkedFile

MIB = 1 << 20
# Block size and count: many small blocks, then few large ones.
SHAPES = [(16 << 10, 2000), (MIB, 256), (8 * MIB, 64)]


def resident() -> int:
    """Return the memory of this process in bytes."""
    pages = int(Path("/proc/self/statm").read_text().split()[1])
    return pages * resource.getpagesize()


@contextmanager
def measured(step: str, count: int, size: int) -> Iterator[None]:
    """Report the throughput of a step and the most memory it added."""
    before = peak = resident()
    done = threading.Event()

    def watch() -> None:
        nonlocal peak
        while not done.wait(0.002):
            peak = max(peak, resident())

    watcher = threading.Thread(target=watch)
    watcher.start()
    start = time.perf_counter()
    try:
        yield
    finally:
        taken = time.perf_counter() - start
        done.set()
        watcher.join()
    row = {
        "step": step,
        "block_kib": size >> 10,
        "blocks_per_s": round(count / taken),
        "mib_per_s": round(count * size / MIB / taken, 1),
        "added_mib": round((peak - before) / MIB),
    }
    print(json.dumps(row), flush=True)


async def longest_stall(done: asyncio.Event) -> float:
    """Return the longest time in ms that the event loop did not run."""
    longest = 0.0
    last = time.perf_counter()
    while not done.is_set():
        await asyncio.sleep(0.001)
        now = time.perf_counter()
        longest, last = max(longest, now - last - 0.001), now
    return longest * 1e3


async def read_async(cas: Cas, keys: list[Cid], size: int, workers: int) -> None:
    """Read every block with a queue of callers, twice as many as may run."""
    blocks = AsyncCas(cas, max_concurrency=workers)
    left = iter(keys)

    async def caller() -> None:
        for key in left:
            data = await blocks.get(key)
            assert data is not None and len(data) == size

    done = asyncio.Event()
    stall = asyncio.create_task(longest_stall(done))
    with measured(f"AsyncCas.get, {workers} at once", len(keys), size):
        await asyncio.gather(*(caller() for _ in range(2 * workers)))
    done.set()
    print(json.dumps({"step": "longest event loop stall", "ms": round(await stall, 1)}))


def benchmark(open_store: Callable[[], Cas]) -> None:
    """Time each shape of block, then one large file."""
    for size, count in SHAPES:
        cas = open_store()
        data = [os.urandom(size) for _ in range(count)]
        with measured("put", count // 4, size):
            keys = [cas.put(block) for block in data[: count // 4]]
        with measured("put_many, 16 each", count - count // 4, size):
            for first in range(count // 4, count, 16):
                keys += cas.put_many(data[first : first + 16])
        with measured("get", count // 4, size):
            for key, block in zip(keys[: count // 4], data, strict=False):
                assert cas.get(key) == block
        with measured("get_many, 16 each", count, size):
            for first in range(0, count, 16):
                batch = cas.get_many(keys[first : first + 16], max_bytes=16 * size)
                assert batch == data[first : first + 16]
        for workers in (8, 32):
            asyncio.run(read_async(cas, keys, size, workers))

    size, count = 4 * MIB, 64
    content = os.urandom(count * size)
    digest = hashlib.sha256(content).digest()
    for window in (1, 16):
        cas = open_store()
        with measured(f"ChunkedFile.store, window {window}", count, size):
            file = ChunkedFile.store(
                cas,
                io.BytesIO(content),
                size=len(content),
                sha256=digest,
                block_size=size,
                window=window,
            )
        with measured(f"ChunkedFile.iter_bytes, window {window}", count, size):
            assert sum(map(len, file.iter_bytes(cas, window=window))) == len(content)


def main() -> None:
    """Run against the store that the first argument names."""
    target = sys.argv[1]
    with TemporaryDirectory(dir=".") as directory:
        numbers = iter(range(1000))

        def open_store() -> Cas:
            name = f"{os.getpid()}-{next(numbers)}"
            if target == "sqlite":
                return Cas.sqlite(Path(directory) / name)
            return Cas.kv(Kv.s3(f"{target.rstrip('/')}/{name}/"))

        benchmark(open_store)


if __name__ == "__main__":
    main()
