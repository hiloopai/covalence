"""Incremental Prolly maps, checked scans and replay from CAS blocks."""

import base64
from pathlib import Path
from typing import cast

import pytest
from covalence import Cas, Cid, IntegrityError, Kv, ProllyMap, StoreError, UnsupportedError, Value
from covalence.cas import walk_blocks


def test_incremental_roots_match_full_builds() -> None:
    cas = Cas.memory()
    rows = [(i.to_bytes(2, "big"), Value(i)) for i in range(256)]
    built = cas.put_map(rows)
    for order in (rows, rows[::-1]):
        index = ProllyMap(cas)
        for key, value in order:
            index.put(key, value)
        assert index.root == built

    index = ProllyMap(cas, built)
    scan = index.range()
    edits = [(rows[0][0], None), (rows[123][0], Value(None)), (b"z", Value(b"new"))]
    expected = rows[1:123] + [(rows[123][0], Value(None))] + rows[124:] + [(b"z", Value(b"new"))]
    root = index.apply(edits)
    assert root == index.root == cas.put_map(expected)
    assert cas.map_get(root, rows[123][0]) == Value(None)
    assert index.get(rows[0][0]) is None
    assert list(scan) == list(ProllyMap(cas, built).range()) == rows
    assert list(index.range()) == expected
    assert index.delete(b"missing") == index.apply([]) == root
    changes = index.diff(built)
    assert index.delete(b"z") == cas.put_map(expected[:-1])
    assert list(changes) == list(index.diff(built, root)) == [
        (rows[0][0], Value(0), None),
        (rows[123][0], Value(123), Value(None)),
        (b"z", None, Value(b"new")),
    ]
    assert list(index.diff(root, root)) == []


def test_binary_prefixes_and_half_open_ranges() -> None:
    index = ProllyMap(Cas.memory())
    keys = [b"", b"a", b"a\xff", b"a\xff\x00", b"b", b"\xff", b"\xff\xff"]
    rows = [(k, Value(k)) for k in keys]
    index.apply(rows)
    for prefix in keys + [b"absent"]:
        assert list(index.prefix(prefix)) == [row for row in rows if row[0].startswith(prefix)]
    assert list(index.range(b"a", b"b")) == rows[1:4]
    assert list(index.range(end=b"a")) == rows[:1]
    assert list(index.range(b"b")) == rows[4:]
    assert list(index.range(b"b", b"b")) == list(index.range(b"b", b"a")) == []


def test_cold_replay_preserves_exact_event_cids(tmp_path: Path) -> None:
    source = Cas.memory()
    events = [source.put_value({"sequence": i}) for i in range(256)]
    # These links share a digest but identify different codecs.
    events.append(events[-1].to_raw())
    rows = [(i.to_bytes(2, "big"), Value(cid)) for i, cid in enumerate(events)]
    index = ProllyMap(source)
    index.apply(rows[:100])
    root = index.apply(rows[100:])

    path = tmp_path / "replay.db"
    fresh = Cas.sqlite_simple(path)
    for cid, data in walk_blocks(source, [root], max_blocks=512, max_bytes=1 << 20):
        assert fresh.put(data) == cid.to_raw()
    del fresh, source, index
    cold = Cas.sqlite_simple(path, read_only=True)
    replay = ProllyMap(cold, Cid(bytes(root)))
    replay.verify()
    for (_, value), expected in zip(replay.range(), events, strict=True):
        link = value.to_native()
        assert isinstance(link, Cid)
        assert bytes(link) == bytes(expected)
    assert Cas.memory().put_map(list(replay.range())) == root
    for i, cid in enumerate(events[:-1]):
        assert cold.get(cid) == Value({"sequence": i}).encode()
    with pytest.raises(UnsupportedError):
        replay.delete(rows[0][0])
    assert replay.root == root


def test_linked_payloads_are_checked_separately() -> None:
    cas = Cas.memory()
    event = Value({"sequence": 1}).cid()
    index = ProllyMap(cas)
    index.put(b"k", Value(event))
    index.verify()
    assert index.get(b"k") == Value(event)
    with pytest.raises(StoreError):
        list(walk_blocks(cas, [index.root], max_blocks=2, max_bytes=4096))


def test_bad_edits_leave_the_root_unchanged() -> None:
    index = ProllyMap(Cas.memory())
    before = index.put(b"a", Value(None))
    for keys in ((b"a", b"a"), (b"z", b"a")):
        with pytest.raises(ValueError):
            index.apply([(keys[0], None), (keys[1], Value(2))])
    with pytest.raises(TypeError):
        # Deliberately violate the signature to check the runtime boundary.
        index.put(b"a", cast(Value, None))
    assert index.root == before
    assert index.get(b"a") == Value(None)
    assert index.delete(b"a") == ProllyMap(Cas.memory()).root


def test_invalid_roots_and_corruption_after_a_cached_read() -> None:
    kv = Kv.memory()
    cas = Cas.kv(kv)
    index = ProllyMap(cas)
    root = index.put(b"x", Value(1))
    for cid in (root.to_raw(), Value(1).cid("sha256")):
        with pytest.raises(ValueError):
            ProllyMap(cas, cid)
        with pytest.raises(ValueError):
            index.diff(cid, cid)
    with pytest.raises(IntegrityError):
        ProllyMap(cas, cas.put_value({"entries": []})).verify()
    assert index.get(b"x") == Value(1)
    digest = base64.b32encode(root.digest).lower().rstrip(b"=")
    kv.put(b"blake3/" + digest + b"/bytes", b"damaged")
    with pytest.raises(IntegrityError):
        index.verify()
    with pytest.raises(IntegrityError):
        index.delete(b"x")
    assert index.root == root


def test_missing_nodes_fail_when_reached() -> None:
    source = Cas.memory()
    rows = [(i.to_bytes(2, "big"), Value(i)) for i in range(1025)]
    root = source.put_map(rows)
    fresh = Cas.memory()
    index = ProllyMap(fresh, root)
    with pytest.raises(StoreError):
        index.get(rows[0][0])
    blocks = list(walk_blocks(source, [root], max_blocks=1024, max_bytes=1 << 20))
    # With unlinked values the last block in breadth-first order is the last leaf.
    for _, data in blocks[:-1]:
        fresh.put(data)
    assert index.get(rows[0][0]) == rows[0][1]
    for iterator in (index.range(), index.diff(fresh.put_map([]))):
        assert next(iterator)[0] == rows[0][0]
        with pytest.raises(StoreError):
            list(iterator)
        assert list(iterator) == []
    with pytest.raises(StoreError):
        index.verify()
    # An edit and its diff can skip the missing, unchanged subtree.
    index.put(rows[0][0], Value(-1))
    assert list(index.diff(root)) == [(rows[0][0], Value(0), Value(-1))]
    fresh.put(blocks[-1][1])
    index.verify()
