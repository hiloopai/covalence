"""Time an operation with pytest-benchmark and count what it asks of its store."""

from collections.abc import Callable, Sequence
from dataclasses import dataclass
from random import Random
from typing import ClassVar, Protocol, TypeVar

from covalence import Cas, Cid
from covalence.cas import CasClient, WriteBatch

S = TypeVar("S")
R = TypeVar("R")


@dataclass(frozen=True)
class Shape:
    """A workload: how many reads of one blob, and how much each read wants.

    These are the four corners of `covalence_cas_bench::Shape`.
    """

    name: str
    blob: int
    reads: int
    range: int | None = None

    ALL: ClassVar[tuple["Shape", ...]]

    @property
    def payload_bytes(self) -> int:
        """The bytes that all the reads want."""
        return self.reads * (self.range or self.blob)

    def payload(self) -> bytes:
        """The blob: pseudorandom bytes, the same on every run."""
        return Random(42).randbytes(self.blob)

    def windows(self) -> list["slice[int, int, None]"]:
        """The part of the blob that each read wants, the same on every run."""
        length = self.range or self.blob
        random = Random(206)
        starts = [random.randint(0, self.blob - length) for _ in range(self.reads)]
        return [slice(start, start + length) for start in starts]


Shape.ALL = (
    Shape("tiny", blob=128, reads=1000),
    Shape("random", blob=2 << 20, reads=20, range=64 << 10),
    Shape("fat", blob=16 << 20, reads=1),
    Shape("cache", blob=1 << 20, reads=1, range=4 << 10),
)


class CountingClient:
    """Count the calls that reach a store, and the bytes they carry.

    A batch is one call. Repeated blocks count each time.
    """

    def __init__(self, store: Cas) -> None:
        """Start with zero counts."""
        self._store = store
        self.reset()

    def reset(self) -> None:
        """Start a new measurement."""
        self.calls = self.bytes_read = self.bytes_written = 0

    def put(self, data: bytes, /) -> Cid:
        """Store a block."""
        self.calls += 1
        self.bytes_written += len(data)
        return self._store.put(data)

    def put_many(self, blocks: Sequence[bytes], /) -> list[Cid]:
        """Store a batch of blocks."""
        self.calls += 1
        self.bytes_written += sum(map(len, blocks))
        return self._store.put_many(blocks)

    def get(self, cid: Cid, /) -> bytes | None:
        """Read a block."""
        self.calls += 1
        data = self._store.get(cid)
        self.bytes_read += len(data or b"")
        return data

    def get_many(self, cids: Sequence[Cid], /, *, max_bytes: int) -> list[bytes | None]:
        """Read a batch of blocks."""
        self.calls += 1
        blocks = self._store.get_many(cids, max_bytes=max_bytes)
        self.bytes_read += sum(len(data or b"") for data in blocks)
        return blocks

    def missing(self, cids: Sequence[Cid], /) -> list[Cid]:
        """Ask which blocks the store lacks."""
        self.calls += 1
        return self._store.missing(cids)


def native(client: CasClient) -> Cas:
    """`client` as a Cas, for operations that take no other client.

    A counted client then sees one call for each block.
    """
    if isinstance(client, Cas):
        return client
    return WriteBatch(client, max_bytes=0).store


class Benchmark(Protocol):
    """The parts of pytest-benchmark's fixture used here. It has no types."""

    name: str
    group: str | None
    extra_info: dict[str, int]

    def __call__(self, target: Callable[[S], R], state: S, /) -> R:
        """Time calls of `target`, and return its last result."""
        ...

    def pedantic(
        self,
        target: Callable[[S], R],
        *,
        setup: Callable[[], tuple[tuple[S], dict[str, object]]],
        rounds: int,
        warmup_rounds: int,
    ) -> R:
        """Time `target` on what each `setup` returns, and return its last result."""
        ...


@dataclass(frozen=True)
class Measure:
    """Measure one case per test, named `suite/operation/shape`.

    - `ops` and `payload_bytes` are the logical operations in one `run`, and
      the bytes its caller asked to move. Results are relative to them.
    - `store` opens the store, and `setup` makes the state that `run` uses.
      Neither is timed.
    - `run` must return `expected`.

    Counts come from an untimed run over a CountingClient. The timed runs use
    the store itself.
    """

    benchmark: Benchmark

    def cold(
        self,
        name: str,
        *,
        ops: int,
        payload_bytes: int,
        store: Callable[[], Cas],
        setup: Callable[[CasClient], S],
        run: Callable[[S], R],
        expected: R,
        rounds: int = 11,
    ) -> None:
        """Measure `run` on new state each time."""
        client = CountingClient(store())
        self._count(name, ops, payload_bytes, client, setup(client), run, expected)
        result = self.benchmark.pedantic(
            run,
            setup=lambda: ((setup(store()),), {}),
            rounds=rounds,
            warmup_rounds=1,
        )
        assert result == expected, name

    def warm(
        self,
        name: str,
        *,
        ops: int,
        payload_bytes: int,
        store: Callable[[], Cas],
        setup: Callable[[CasClient], S],
        run: Callable[[S], R],
        expected: R,
    ) -> None:
        """Measure `run` on state that an earlier `run` has already used."""
        client = CountingClient(store())
        state = setup(client)
        assert run(state) == expected, name
        self._count(name, ops, payload_bytes, client, state, run, expected)
        state = setup(store())
        run(state)
        assert self.benchmark(run, state) == expected, name

    def _count(
        self,
        name: str,
        ops: int,
        payload_bytes: int,
        client: CountingClient,
        state: S,
        run: Callable[[S], R],
        expected: R,
    ) -> None:
        client.reset()
        assert run(state) == expected, name
        self.benchmark.name = name
        self.benchmark.group = name.split("/")[0]
        self.benchmark.extra_info.update(
            ops=ops,
            payload_bytes=payload_bytes,
            calls=client.calls,
            bytes_read=client.bytes_read,
            bytes_written=client.bytes_written,
        )
