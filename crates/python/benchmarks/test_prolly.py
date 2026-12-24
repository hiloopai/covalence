"""Incremental and whole-map Prolly operations on 16,384 event links.

An edit's payload is the keys and values it changes, so a rebuild shows what
an incremental edit saves. A read's payload is the keys and values it covers.
"""

from collections.abc import Callable, Iterable, Iterator
from dataclasses import dataclass
from pathlib import Path

import pytest
from covalence import Cas, Cid, ProllyMap, Value
from covalence.cas import CasClient, walk_blocks

from .harness import Measure, native

ROWS = 16_384
STRIDE = 256

Row = tuple[bytes, Value]
Change = tuple[bytes, Value | None, Value | None]


def payload(rows: Iterable[Row]) -> int:
    """The size of the keys and encoded values."""
    return sum(len(key) + len(value.encode()) for key, value in rows)


@dataclass(frozen=True)
class Events:
    """A map before and after evenly spaced edits, with every node in `source`."""

    source: Cas
    rows: list[Row]
    edits: list[Row]
    single: list[Row]
    updated: list[Row]
    old: Cid
    one: Cid
    new: Cid

    @property
    def changes(self) -> list[Change]:
        """What a diff from the old map to the new one yields."""
        before = self.rows[::STRIDE]
        return [
            (key, old, new)
            for (_, old), (key, new) in zip(before, self.edits, strict=True)
        ]

    @property
    def window(self) -> list[Row]:
        """The middle rows of the new map."""
        return self.updated[ROWS // 2 : ROWS // 2 + STRIDE]

    def tree(self, client: CasClient) -> ProllyMap:
        """The new map."""
        return ProllyMap(native(client), self.new)


@pytest.fixture(scope="module")
def events() -> Events:
    """Build the maps."""
    source = Cas.memory()

    def row(index: int, event: int) -> Row:
        return index.to_bytes(4, "big"), Value(source.put_value({"event": event}))

    rows = [row(i, i) for i in range(ROWS)]
    edits = [row(i, ROWS + i) for i in range(0, ROWS, STRIDE)]
    single = rows.copy()
    single[ROWS // 2] = edits[ROWS // 2 // STRIDE]
    updated = rows.copy()
    updated[::STRIDE] = edits
    old, one, new = map(source.put_map, (rows, single, updated))
    return Events(source, rows, edits, single, updated, old, one, new)


def put_each(tree: ProllyMap, edits: list[Row]) -> Cid:
    """Apply `edits` one at a time."""
    for key, value in edits:
        tree.put(key, value)
    return tree.root


Edit = Callable[[Events, Cas, ProllyMap], Cid]
ONE_EDIT: dict[str, Edit] = {
    "put": lambda events, cas, tree: tree.put(*events.single[ROWS // 2]),
    "rebuild_one": lambda events, cas, tree: cas.put_map(events.single),
}
ALL_EDITS: dict[str, Edit] = {
    "apply": lambda events, cas, tree: tree.apply(events.edits),
    "repeated_put": lambda events, cas, tree: put_each(tree, events.edits),
    "rebuild_batch": lambda events, cas, tree: cas.put_map(events.updated),
}


@pytest.mark.parametrize("operation", [*ONE_EDIT, *ALL_EDITS])
def test_edit(measure: Measure, events: Events, operation: str) -> None:
    """Start from the old nodes alone. Both ways to edit give the same root."""
    one = operation in ONE_EDIT
    edit = (ONE_EDIT if one else ALL_EDITS)[operation]
    edits = [events.single[ROWS // 2]] if one else events.edits

    def setup(client: CasClient) -> tuple[Cas, ProllyMap]:
        cas = native(client)
        return cas, ProllyMap(cas, cas.put_map(events.rows))

    measure.cold(
        f"python_prolly/{operation}/events",
        ops=len(edits),
        payload_bytes=payload(edits),
        store=Cas.memory,
        setup=setup,
        run=lambda state: edit(events, *state),
        expected=events.one if one else events.new,
    )


@pytest.mark.parametrize("operation", ["range", "prefix"])
def test_scan(measure: Measure, events: Events, operation: str) -> None:
    """Read 256 adjacent rows."""
    start = events.window[0][0]
    end = events.updated[ROWS // 2 + STRIDE][0]

    def run(tree: ProllyMap) -> list[Row]:
        rows = tree.range(start, end) if operation == "range" else tree.prefix(start[:-1])
        return list(rows)

    measure.cold(
        f"python_prolly/{operation}/events",
        ops=1,
        payload_bytes=payload(events.window),
        store=lambda: events.source,
        setup=events.tree,
        run=run,
        expected=events.window,
    )


def scan_both(events: Events, client: CasClient) -> list[Change]:
    """Diff by reading both maps. The edits never change the key set."""
    before = ProllyMap(native(client), events.old).range()
    after = events.tree(client).range()
    return [
        (key, old, new)
        for (key, old), (_, new) in zip(before, after, strict=True)
        if old != new
    ]


@pytest.mark.parametrize("operation", ["diff", "scan_diff"])
def test_diff(measure: Measure, events: Events, operation: str) -> None:
    """Find the edits, by comparing trees or by scanning both maps."""

    def run(client: CasClient) -> list[Change]:
        if operation == "diff":
            return list(events.tree(client).diff(events.old))
        return scan_both(events, client)

    measure.cold(
        f"python_prolly/{operation}/events",
        ops=1,
        payload_bytes=2 * payload(events.edits),
        store=lambda: events.source,
        setup=lambda client: client,
        run=run,
        expected=events.changes,
    )


@pytest.fixture(scope="module")
def database(events: Events, tmp_path_factory: pytest.TempPathFactory) -> Path:
    """A SQLite store that holds only the blocks the new map reaches."""
    path = tmp_path_factory.mktemp("prolly") / "blocks.db"
    blocks = list(reachable(events, events.source))
    copied = Cas.sqlite_simple(path).put_many([data for _, data in blocks])
    assert copied == [cid.to_raw() for cid, _ in blocks]
    return path


def reachable(events: Events, client: CasClient) -> Iterator[tuple[Cid, bytes]]:
    """Every map node and event block of the new map."""
    return walk_blocks(client, [events.new], max_blocks=2 * ROWS, max_bytes=16 << 20)


def replay(events: Events, client: CasClient) -> list[Row]:
    """Check the whole map, then read every row."""
    tree = events.tree(client)
    tree.verify()
    return list(tree.range())


def verify_graph(events: Events, client: CasClient) -> set[Cid]:
    """Check the whole map, then walk the event blocks too."""
    events.tree(client).verify()
    return {cid for cid, _ in reachable(events, client)}


@pytest.mark.parametrize("operation", ["verify", "replay", "rebuild", "verify_graph"])
def test_reopened(
    measure: Measure, events: Events, database: Path, operation: str
) -> None:
    """Read the whole map from a newly opened store. The OS may cache its pages.

    `rebuild` writes to a second store in memory, which is not counted.
    """
    runs: dict[str, tuple[Callable[[CasClient], object], object]] = {
        "verify": (lambda client: events.tree(client).verify(), None),
        "replay": (lambda client: replay(events, client), events.updated),
        "rebuild": (
            lambda client: Cas.memory().put_map(list(events.tree(client).range())),
            events.new,
        ),
        "verify_graph": (
            lambda client: verify_graph(events, client),
            {cid for cid, _ in reachable(events, events.source)},
        ),
    }
    run, expected = runs[operation]
    measure.cold(
        f"python_prolly/cold_{operation}/events",
        ops=1,
        payload_bytes=payload(events.updated),
        store=lambda: Cas.sqlite_simple(database, read_only=True),
        setup=lambda client: client,
        run=run,
        expected=expected,
    )
