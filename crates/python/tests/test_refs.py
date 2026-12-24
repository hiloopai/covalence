"""One suite for every store of refs, whatever language it is written in.

A new store needs one more entry in STORES. The S3 one runs if COVALENCE_TEST_S3
is an s3:// scratch prefix that the AWS configuration in the environment can
write to. It leaves its objects there.
"""

import builtins
import os
import uuid
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from threading import Barrier, Lock
from typing import TypeVarTuple

import pytest
from covalence import Cas, Cid, StoreError
from covalence.refs import (
    Head,
    MemoryRefs,
    RefConflictError,
    Refs,
    S3Refs,
    SqliteRefs,
)

ROOTS = [Cid.of(bytes([n]), "blake3", "drisl") for n in range(3)]
OTHER = "7-1"
Args = TypeVarTuple("Args")


class DictRefs(Refs):
    """A store written outside the library."""

    def __init__(self) -> None:
        self.lock = Lock()
        self.cells: dict[str, tuple[Cid | None, int]] = {}

    def get(self, name: str, /) -> Head | None:
        if not 1 <= len(name.encode()) <= 256:
            raise ValueError("a ref name has 1 to 256 bytes")
        root, generation = self.cells.get(name, (None, 0))
        return None if root is None else Head(root, f"1-{generation}")

    def write(self, name: str, expected: str | None, root: Cid | None) -> Head | None:
        with self.lock:
            current = self.get(name)
            if (current and current.version) != expected:
                error = RefConflictError("conflict")
                error.current = current
                raise error
            _, generation = self.cells.get(name, (None, 0))
            self.cells[name] = root, generation + 1
            return self.get(name)

    def create(self, name: str, root: Cid, /) -> Head:
        head = self.write(name, None, root)
        assert head is not None
        return head

    def compare_and_swap(self, name: str, expected: str, root: Cid, /) -> Head:
        head = self.write(name, expected, root)
        assert head is not None
        return head

    def delete(self, name: str, expected: str, /) -> None:
        self.write(name, expected, None)

    def list(
        self, prefix: str = "", /, *, after: str = "", limit: int = 1000
    ) -> builtins.list[tuple[str, Head]]:
        names = sorted(self.cells, key=str.encode)
        heads = [
            (name, head)
            for name in names
            if name.startswith(prefix) and name.encode() > after.encode()
            if (head := self.get(name))
        ]
        return heads[:limit]


def s3(_: Path) -> Refs:
    location = os.environ.get("COVALENCE_TEST_S3")
    if location is None:
        pytest.skip("set COVALENCE_TEST_S3 to an s3:// scratch prefix")
    return S3Refs(f"{location.rstrip('/')}/{uuid.uuid4()}/")


STORES: dict[str, Callable[[Path], Refs]] = {
    "dict": lambda _: DictRefs(),
    "memory": lambda _: MemoryRefs(),
    "s3": s3,
    "sqlite": lambda directory: SqliteRefs(directory / "refs.db"),
}


@pytest.fixture(params=STORES)
def refs(request: pytest.FixtureRequest, tmp_path: Path) -> Refs:
    return STORES[request.param](tmp_path)


def conflict(call: Callable[[*Args], object], *args: *Args) -> Head | None:
    """The head that a refused write found."""
    with pytest.raises(RefConflictError) as raised:
        call(*args)
    return raised.value.current


def test_only_the_expected_state_changes(refs: Refs) -> None:
    a, b, c = ROOTS
    assert refs.get("main") is None
    assert conflict(refs.compare_and_swap, "main", OTHER, a) is None
    assert conflict(refs.delete, "main", OTHER) is None
    first = refs.create("main", a)
    assert first.root == a
    assert refs.get("main") == first
    assert conflict(refs.create, "main", b) == first
    second = refs.compare_and_swap("main", first.version, b)
    assert second.root == b
    assert conflict(refs.compare_and_swap, "main", first.version, c) == second
    assert conflict(refs.delete, "main", first.version) == second
    refs.delete("main", second.version)
    assert refs.get("main") is None
    assert conflict(refs.delete, "main", second.version) is None
    third = refs.create("main", a)
    assert len({first.version, second.version, third.version}) == 3
    assert conflict(refs.compare_and_swap, "main", first.version, c) == third


def test_names_are_listed_in_byte_order(refs: Refs) -> None:
    names = ["a", "a b", "a/", "a/b", "a/é", "ab", "b", "\uffff", "🦀"]
    heads = {name: refs.create(name, ROOTS[0]) for name in reversed(names)}
    gone = refs.create("a/a", ROOTS[0])
    refs.delete("a/a", gone.version)
    for prefix in ["", "a", "a/", "z"]:
        expected = [(name, heads[name]) for name in names if name.startswith(prefix)]
        assert refs.list(prefix) == expected
        found: list[tuple[str, Head]] = []
        while page := refs.list(prefix, after=found[-1][0] if found else "", limit=2):
            found += page
        assert found == expected
    for name in ["", "é" * 129]:
        with pytest.raises(ValueError):
            refs.get(name)
        with pytest.raises(ValueError):
            refs.create(name, ROOTS[0])


def test_racing_writers_lose_no_update(refs: Refs) -> None:
    writers, rounds = 4, 5
    barrier = Barrier(writers)
    refs.create("main", ROOTS[0])

    def write(_: int) -> set[str]:
        won: set[str] = set()
        barrier.wait()
        while len(won) < rounds:
            head = refs.get("main")
            assert head is not None
            try:
                won.add(refs.compare_and_swap("main", head.version, ROOTS[1]).version)
            except RefConflictError:
                pass
        return won

    with ThreadPoolExecutor(writers) as pool:
        won = list(pool.map(write, range(writers)))
    assert len(set().union(*won)) == writers * rounds


def test_a_file_holds_refs_and_their_blocks(tmp_path: Path) -> None:
    path = tmp_path / "store.db"
    blocks, refs = Cas.sqlite(path), SqliteRefs(path)
    head = refs.create("main", blocks.put_value({"n": 1}))
    del blocks, refs
    assert SqliteRefs(path).get("main") == head
    assert Cas.sqlite(path).get_fact(head.root) is not None


def test_bad_arguments_are_not_conflicts(tmp_path: Path) -> None:
    refs = MemoryRefs()
    root = ROOTS[0]
    for version in ["", "1", "x-1", "1-x", "01-1", "1-+1"]:
        with pytest.raises(ValueError):
            refs.compare_and_swap("main", version, root)
        with pytest.raises(ValueError):
            refs.delete("main", version)
        with pytest.raises(ValueError):
            Head(root, version)
    # A root links to a block, so it has a DASL codec and hash.
    with pytest.raises(ValueError):
        refs.create("main", Cid.of(b"", "sha1"))
    with pytest.raises(ValueError):
        refs.list(limit=0)
    with pytest.raises(StoreError):
        SqliteRefs(tmp_path / "absent" / "refs.db")
    with pytest.raises(ValueError):
        S3Refs("s3://bucket/refs", "again")


def test_heads_are_values() -> None:
    head = MemoryRefs().create("main", ROOTS[0])
    assert head == Head(head.root, head.version)
    assert hash(head) == hash(Head(head.root, head.version))
    assert head != Head(ROOTS[1], head.version)
    assert repr(head) == f"Head({head.root!r}, '{head.version}')"
    assert RefConflictError("").current is None
