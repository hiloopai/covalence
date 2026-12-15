"""Verified traversal of raw and linked blocks."""

import pytest
from covalence import Cas, Cid, IntegrityError, StoreError, Value
from covalence.cas import walk_blocks


class Source:
    """Serve only the supplied raw keys, including SHA-256 keys."""

    def __init__(self, blocks: dict[Cid, bytes]) -> None:
        self.blocks = blocks

    def get(self, cid: Cid) -> bytes | None:
        return self.blocks.get(cid)

    def put(self, data: bytes) -> Cid:
        raise AssertionError("unexpected write")


def test_mixed_links_and_roots_preserve_codecs_and_count_once() -> None:
    leaf = Cid.of(b"x")
    parent = Value([leaf, leaf])
    cid, data = parent.cid("sha256"), parent.encode()
    source = Source({cid.to_raw(): data, leaf: b"x"})
    roots = [cid.to_raw(), cid, cid]
    size = 2 * len(data) + 1
    assert list(walk_blocks(source, roots, max_blocks=3, max_bytes=size)) == [
        (cid.to_raw(), data),
        (cid, data),
        (leaf, b"x"),
    ]
    with pytest.raises(ValueError, match="max_bytes"):
        list(walk_blocks(source, roots, max_blocks=3, max_bytes=size - 1))


def test_pending_links_count_toward_limit() -> None:
    store = Cas.memory()
    root = store.put_value([Cid.of(b"a"), Cid.of(b"b")], profile="bdasl")
    with pytest.raises(ValueError, match="max_blocks"):
        next(walk_blocks(store, [root], max_blocks=2, max_bytes=1024))
    blocks = walk_blocks(store, [root], max_blocks=3, max_bytes=1024)
    assert next(blocks)[0] == root
    with pytest.raises(StoreError, match="missing block"):
        next(blocks)


def test_invalid_blocks_are_never_yielded() -> None:
    data = b"\xa0\x00"  # Trailing bytes invalidate DRISL even when the digest matches.
    cid = Cid.of(data, codec="drisl")
    for stored in (data, Value({}).encode()):
        source = Source({cid.to_raw(): stored})
        with pytest.raises(IntegrityError):
            next(walk_blocks(source, [cid], max_blocks=1, max_bytes=100))
    for root in (Cid.of(b"x", "sha3_256"), Cid.of(b"x", "sha256", "git-raw")):
        with pytest.raises(IntegrityError):
            next(walk_blocks(Source({}), [root], max_blocks=1, max_bytes=100))


def test_zero_and_negative_limits() -> None:
    store = Cas.memory()
    empty = store.put(b"")
    assert list(walk_blocks(store, [], max_blocks=0, max_bytes=0)) == []
    assert list(walk_blocks(store, [empty], max_blocks=1, max_bytes=0)) == [(empty, b"")]
    with pytest.raises(ValueError):
        list(walk_blocks(store, [empty], max_blocks=0, max_bytes=0))
    with pytest.raises(ValueError):
        list(walk_blocks(store, [], max_blocks=1, max_bytes=-1))
