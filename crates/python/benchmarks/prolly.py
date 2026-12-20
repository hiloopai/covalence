"""Measure incremental Prolly operations on a release wheel. Emit timings as JSON."""

import json
import platform
from collections import defaultdict
from collections.abc import Callable, Iterator
from pathlib import Path
from statistics import median_low
from tempfile import TemporaryDirectory
from time import perf_counter_ns
from typing import Final, TypedDict, TypeVar

from covalence import Cas, Cid, ProllyMap, Value, __version__
from covalence.cas import walk_blocks

ROWS: Final = 16_384
STRIDE: Final = 256
TRIALS: Final = 11


Row = tuple[bytes, Value]
Change = tuple[bytes, Value | None, Value | None]
EditCase = tuple[str, Callable[[Cas, ProllyMap], Cid], Cid]
T = TypeVar("T")


class Report(TypedDict):
    """Fixture metadata and checked wall-clock timings in nanoseconds."""

    python: str
    covalence: str
    rows: int
    replacements: int
    scan_rows: int
    reachable_blocks: int
    root: str
    median_ns: dict[str, int]
    samples_ns: dict[str, list[int]]


def benchmark(path: Path) -> Report:
    """Time operations against an in-memory index and a fresh SQLite copy."""
    source = Cas.memory()
    rows: list[Row] = [
        (i.to_bytes(4, "big"), Value(source.put_value({"event": i})))
        for i in range(ROWS)
    ]
    edits: list[Row] = [
        (rows[i][0], Value(source.put_value({"event": ROWS + i})))
        for i in range(0, ROWS, STRIDE)
    ]
    mid = ROWS // 2
    single = rows.copy()
    single[mid] = edits[mid // STRIDE]
    updated = rows.copy()
    updated[::STRIDE] = edits
    old, one, new = map(source.put_map, (rows, single, updated))
    changes: list[Change] = [
        (k, a, b) for (_, a), (k, b) in zip(rows[::STRIDE], edits, strict=True)
    ]
    start, end = rows[mid][0], rows[mid + STRIDE][0]
    window = updated[mid : mid + STRIDE]

    def blocks(store: Cas) -> Iterator[tuple[Cid, bytes]]:
        return walk_blocks(store, [new], max_blocks=2 * ROWS, max_bytes=16 << 20)

    # Copy only reachable blocks. Each cold trial opens a new connection and tree.
    closure = list(blocks(source))
    copied = Cas.sqlite_simple(path).put_many([data for _, data in closure])
    assert copied == [cid.to_raw() for cid, _ in closure]

    def puts(index: ProllyMap) -> Cid:
        for key, value in edits:
            index.put(key, value)
        return index.root

    def scan_diff() -> list[Change]:
        # This workload replaces values without changing the key set.
        before = ProllyMap(source, old).range()
        after = ProllyMap(source, new).range()
        return [(k, a, b) for (k, a), (_, b) in zip(before, after, strict=True) if a != b]

    def cold() -> ProllyMap:
        return ProllyMap(Cas.sqlite_simple(path, read_only=True), new)

    def replay() -> list[Row]:
        index = cold()
        index.verify()
        return list(index.range())

    def verify_graph() -> int:
        store = Cas.sqlite_simple(path, read_only=True)
        ProllyMap(store, new).verify()
        return sum(1 for _ in blocks(store))

    samples: defaultdict[str, list[int]] = defaultdict(list)

    def measure(name: str, operation: Callable[[], T], expected: T) -> None:
        start_ns = perf_counter_ns()
        result = operation()
        elapsed = perf_counter_ns() - start_ns
        assert result == expected, name
        samples[name].append(elapsed)

    edit_cases: tuple[EditCase, ...] = (
        ("put", lambda cas, tree: tree.put(*single[mid]), one),
        ("rebuild_one", lambda cas, tree: cas.put_map(single), one),
        ("apply", lambda cas, tree: tree.apply(edits), new),
        ("repeated_put", lambda cas, tree: puts(tree), new),
        ("rebuild_batch", lambda cas, tree: cas.put_map(updated), new),
    )
    for _ in range(TRIALS + 1):
        # Start each edit path with the old nodes only. Preparation is untimed.
        for name, operation, expected in edit_cases:
            store = Cas.memory()
            root = store.put_map(rows)
            assert root == old
            index = ProllyMap(store, root)
            measure(name, lambda: operation(store, index), expected)

        measure("range", lambda: list(ProllyMap(source, new).range(start, end)), window)
        measure("prefix", lambda: list(ProllyMap(source, new).prefix(start[:-1])), window)
        measure("diff", lambda: list(ProllyMap(source, new).diff(old)), changes)
        measure("scan_diff", scan_diff, changes)
        measure("cold_verify", lambda: cold().verify(), None)
        measure("cold_replay", replay, updated)
        target = Cas.memory()
        measure("cold_rebuild", lambda: target.put_map(list(cold().range())), new)
        measure("cold_verify_graph", verify_graph, len(closure))

    # Discard the first round as warm-up. Report raw samples alongside medians.
    return {
        "python": platform.python_version(),
        "covalence": __version__,
        "rows": len(rows),
        "replacements": len(edits),
        "scan_rows": len(window),
        "reachable_blocks": len(closure),
        "root": str(new),
        "median_ns": {k: median_low(v[1:]) for k, v in samples.items()},
        "samples_ns": {k: v[1:] for k, v in samples.items()},
    }


if __name__ == "__main__":
    with TemporaryDirectory() as directory:
        print(json.dumps(benchmark(Path(directory) / "blocks.db"), indent=2))
