"""Negotiate exact CIDs and verify batches, closures and receipt paths."""

from collections.abc import Iterator

import pytest
from covalence import Cas, Cid, IntegrityError, StoreError, Value
from covalence.cas import BlockTransfer, read_path, verify_closure

LIMITS = dict(max_blocks=8, max_bytes=1024, max_block_bytes=256)


def transfer(**limits: int) -> BlockTransfer:
    return BlockTransfer(**(dict(LIMITS, max_offer=2, max_batch_bytes=512) | limits))


@pytest.mark.parametrize("overlap", [0, 1, 3])
def test_exchange(overlap: int) -> None:
    src, dst = Cas.memory(), Cas.memory()
    a, b = src.put_many([b"a", b"b"])
    root = src.put_value([a, b, a], profile="bdasl")
    expected = verify_closure(src, [root], max_depth=1, **LIMITS)
    assert expected == [a, b, root]
    for key in expected[:overlap]:
        block = src.get(key)
        assert block is not None
        dst.put(block)

    tx, rx = transfer(), transfer()
    sent = []
    for offered in (expected[:2], expected[2:]):
        requested = rx.missing(dst, offered)
        blocks = tx.send(src, offered, requested)
        receipt = rx.receive(dst, requested, blocks)
        tx.acknowledge(receipt)
        sent.extend(receipt)
    assert sent == expected[overlap:]
    assert verify_closure(dst, [root], max_depth=1, **LIMITS) == expected


def test_validate_entire_batch_before_writing() -> None:
    dst = Cas.memory()
    a, bad = Cid.of(b"a"), Cid.of(b"\xff", codec="drisl")
    rx = transfer()
    for payload in ([b"a"], [b"a", b"wrong"], [b"a", b"\xff"]):
        with pytest.raises(IntegrityError):
            rx.receive(dst, [a, bad], payload)
        assert dst.get(a) is None
    with pytest.raises(IntegrityError):
        rx.receive(dst, [a, a], [b"a", b"a"])
    with pytest.raises(IntegrityError):
        transfer().send({a: b"bad"}, [a], [a])


class Provider:
    def __init__(self) -> None:
        self.store = Cas.memory()
        self.reads: list[Cid] = []

    def get(self, key: Cid) -> bytes | None:
        self.reads.append(key)
        return self.store.get(key)

    def put(self, data: bytes) -> Cid:
        return self.store.put(data)


def test_missing_subsets_and_receipts_are_exact() -> None:
    src = Provider()
    a = src.store.put_value([])
    b = src.put(b"b")
    tx = transfer()
    for invalid in ([b, a], [a, a], [a.to_raw()], [Cid.of(b"other")]):
        with pytest.raises(IntegrityError):
            tx.send(src, [a, b], invalid)
    assert tx.send(src, [a, b], []) == []
    assert src.reads == []
    assert tx.send(src, [a, b], [a]) == [src.store.get(a)]
    assert src.reads == [a]
    for invalid in ([], [a.to_raw()], [a, b]):
        with pytest.raises(IntegrityError):
            tx.acknowledge(invalid)
    with pytest.raises(IntegrityError, match="receipt"):
        tx.send(src, [b], [b])
    tx.acknowledge([a])


def test_mixed_hashes_require_matching_write_receipts() -> None:
    leaf = Cid.of(b"abc", "sha256")
    value = Value([leaf])
    root = value.cid()
    blocks = {leaf: b"abc", root: value.encode()}

    class Mixed(Provider):
        def get(self, key: Cid) -> bytes | None:
            return blocks.get(key)

    assert verify_closure(Mixed(), [root], max_depth=1, **LIMITS) == [leaf, root]
    payload = transfer().send(blocks, blocks, [leaf])
    with pytest.raises(IntegrityError, match="receipt"):
        transfer().receive(Cas.memory(), [leaf], payload)


def test_bound_offers_before_probing_and_reject_provider_errors() -> None:
    class Backend(Provider):
        def missing(self, keys: list[Cid]) -> list[Cid]:
            self.reads.extend(keys)
            return list(reversed(keys))

        def put_many(self, blocks: list[bytes]) -> list[Cid]:
            return [Cid.of(data) for data in reversed(blocks)]

    target = Backend()
    a, b = Cid.of(b"a"), Cid.of(b"b")
    rx = transfer(max_blocks=2)

    def oversized() -> Iterator[Cid]:
        yield from (a, b, Cid.of(b"c"))
        raise AssertionError("unbounded iteration")

    with pytest.raises(OverflowError, match="max_offer"):
        rx.missing(target, oversized())
    with pytest.raises(IntegrityError):
        rx.missing(target, [a, a])
    assert target.reads == []
    with pytest.raises(IntegrityError):
        rx.missing(target, [a, b])
    assert target.reads == [a, b]
    with pytest.raises(IntegrityError, match="receipt"):
        rx.receive(target, [a, b], [b"a", b"b"])
    with pytest.raises(OverflowError, match="max_blocks"):
        rx.receive(target, [a], [b"a"])


def test_preexisting_blocks_need_closure_verification() -> None:
    store = Cas.memory()
    child = Cid.of(b"absent")
    root = store.put_value({"ref": child}, profile="bdasl")
    assert not transfer().missing(store, [root])
    with pytest.raises(StoreError, match=str(child)):
        verify_closure(store, [root], max_depth=1, **LIMITS)

    class Corrupt(Provider):
        def get(self, key: Cid) -> bytes:
            return b"corrupt"

    assert not transfer().missing(Corrupt(), [child])
    with pytest.raises(IntegrityError):
        verify_closure(Corrupt(), [child], max_depth=0, **LIMITS)


def test_independent_inclusive_limits_across_batches() -> None:
    dst = Cas.memory()
    keys = [Cid.of(b"abc"), Cid.of(b"d")]
    rx = transfer(max_blocks=2, max_bytes=4, max_block_bytes=3, max_batch_bytes=3)
    with pytest.raises(OverflowError, match="max_batch_bytes"):
        rx.receive(dst, keys, [b"abc", b"d"])
    with pytest.raises(OverflowError, match="max_block_bytes"):
        rx.receive(dst, keys[:1], [b"abcd"])
    assert dst.get(keys[0]) is None
    rx.receive(dst, keys[:1], [b"abc"])
    with pytest.raises(OverflowError, match="max_bytes"):
        rx.receive(dst, keys[:1], [b"abc"])
    rx.receive(dst, keys[1:], [b"d"])
    with pytest.raises(OverflowError, match="max_blocks"):
        rx.receive(dst, keys[1:], [b"d"])

    tx = transfer(max_bytes=3)
    assert tx.send(dst, keys, keys[:1]) == [b"abc"]
    tx.acknowledge(keys[:1])
    with pytest.raises(OverflowError, match="max_bytes"):
        tx.send(dst, keys, keys[1:])
    with pytest.raises(ValueError):
        transfer(max_offer=-1)
    with pytest.raises(ValueError):
        transfer(max_bytes=True)


def test_shared_depth_and_receipt_path() -> None:
    src = Provider()
    leaf = src.put(b"hello")
    inner = src.store.put_value({"links": [leaf]}, profile="bdasl")
    root = src.store.put_value([inner, str(leaf)], profile="bdasl")
    path = [root, inner, leaf]
    with pytest.raises(OverflowError, match="max_depth"):
        verify_closure(src, [inner, root], max_depth=1, **LIMITS)
    assert verify_closure(src, [inner, root], max_depth=2, **LIMITS) == path[::-1]
    src.reads.clear()
    with pytest.raises(IntegrityError):
        read_path(src, root, path[1:], **LIMITS)
    with pytest.raises(OverflowError, match="max_blocks"):
        read_path(src, root, path, **dict(LIMITS, max_blocks=2))
    assert not src.reads
    for child in (inner.to_raw(), leaf):
        with pytest.raises(IntegrityError):
            read_path(src, root, [root, child], **LIMITS)
    assert src.reads == [root, root]

    sizes = [len(src.store.get(cid) or b"") for cid in path]
    exact = dict(max_blocks=3, max_bytes=sum(sizes), max_block_bytes=max(sizes))
    assert read_path(src, root, path, **exact) == b"hello"
    for bound in exact:
        reduced = exact | {bound: exact[bound] - 1}
        with pytest.raises(OverflowError, match=bound):
            read_path(src, root, path, **reduced)
        with pytest.raises(OverflowError, match=bound):
            verify_closure(src, [root], max_depth=2, **reduced)
